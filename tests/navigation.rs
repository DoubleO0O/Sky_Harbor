use sky_harbor::fs_ops::{EntryId, Stamp, trash::Trash};
use sky_harbor::navigation::*;
use sky_harbor::storage;
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::PathBuf,
};
use tempfile::tempdir;

fn sample_selection() -> Selected {
    let d = tempdir().unwrap();
    Selected::File(EntryId::read(d.path()).unwrap())
}

#[test]
fn resolve_relative_links_only_in_the_parent_seen_by_the_listing() {
    use std::os::unix::fs::symlink;
    let d = tempdir().unwrap();
    let parent = d.path().join("folder");
    let other = d.path().join("other");
    let item = parent.join("item");
    fs::create_dir_all(parent.join("target")).unwrap();
    fs::create_dir_all(other.join("target")).unwrap();
    symlink("target", &item).unwrap();
    fs::hard_link(&item, other.join("item")).unwrap();
    let selected = EntryId::read(&item).unwrap();
    assert_eq!(
        OpenTarget::resolve(item.clone(), selected).unwrap(),
        OpenTarget::Directory(parent.join("target"))
    );
    fs::rename(&parent, d.path().join("kept")).unwrap();
    fs::rename(&other, &parent).unwrap();
    let now = EntryId::read(&item).unwrap();
    assert_eq!(selected.stamp, now.stamp);
    assert_ne!(selected.parent, now.parent);
    assert!(OpenTarget::resolve(item.clone(), selected).is_err());
    assert!(selected.metadata(&item).is_err());
    assert!(now.metadata(&item).unwrap().is_symlink());
    assert_eq!(
        OpenTarget::resolve(item, now).unwrap(),
        OpenTarget::Directory(parent.join("target"))
    );
}

#[test]
fn opening_preserves_public_file_names_and_rejects_special_or_broken_targets() {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let d = tempdir().unwrap();
    let file = d.path().join(OsString::from_vec(b"raw-\xff".to_vec()));
    let alias = d.path().join("alias");
    let broken = d.path().join("broken");
    let socket = d.path().join("socket");
    let _listener = UnixListener::bind(&socket).unwrap();
    fs::write(&file, b"contents").unwrap();
    symlink(&file, &alias).unwrap();
    symlink("missing", &broken).unwrap();
    for path in [file, alias] {
        let selected = EntryId::read(&path).unwrap();
        assert_eq!(
            OpenTarget::resolve(path.clone(), selected).unwrap(),
            OpenTarget::File(path)
        );
    }
    for path in [broken, socket] {
        let selected = EntryId::read(&path).unwrap();
        assert!(OpenTarget::resolve(path, selected).is_err());
    }
}

#[test]
fn explicit_file_locations_reveal_hidden_leaf_names_in_the_target_tab_only() {
    let root = tempdir().unwrap();
    let dir = root.path().join(".private");
    fs::create_dir(&dir).unwrap();
    let visible = dir.join("ordinary.txt");
    let hidden = dir.join(OsString::from_vec(b".raw-\xff".to_vec()));
    for file in [&visible, &hidden] {
        fs::write(file, "contents").unwrap();
    }
    let selection = |files: Vec<PathBuf>| {
        let mut found = Locations::inspect(files, false);
        assert!(found.missing.is_empty());
        let (parent, items) = found.groups.pop().unwrap();
        assert_eq!(parent, dir);
        items
    };
    let mut browser = Browser::default();
    let place = Place::folder(&dir);
    let target = browser.locate(place.clone(), selection(vec![visible.clone()]));
    assert!(!browser.tab_mut(target).unwrap().show_hidden);
    let other = browser.new_tab(target.window, Place::Home).unwrap();
    browser.tab_mut(target).unwrap().query = "unrelated".into();
    let items = selection(vec![visible.clone(), hidden.clone()]);
    assert_eq!(browser.locate(place.clone(), items.clone()), target);
    let tab = browser.tab_mut(target).unwrap();
    assert!(tab.show_hidden);
    assert!(tab.query.is_empty());
    assert_eq!(tab.selected, items);
    assert_eq!(
        tab.selected[&hidden].entry(),
        EntryId::read(&hidden).unwrap()
    );
    assert!(!browser.tab_mut(other).unwrap().show_hidden);
    assert_eq!(browser.locate(place, selection(vec![visible])), target);
    assert!(browser.tab_mut(target).unwrap().show_hidden);
}

#[test]
fn locate_binds_each_selected_file_to_the_generation_seen_by_the_worker() {
    let dir = tempdir().unwrap();
    let file = dir.path().join(OsString::from_vec(b"raw-\xff".to_vec()));
    let stable = dir.path().join("stable");
    fs::write(&file, b"before").unwrap();
    fs::write(&stable, b"keep").unwrap();
    let initial = EntryId::read(&file).unwrap();
    let mtime = fs::metadata(&file).unwrap().modified().unwrap();
    let mut browser = Browser::default();
    let inspect = || {
        let mut locations = Locations::inspect([file.clone(), stable.clone()], false);
        assert!(locations.missing.is_empty());
        assert_eq!(locations.groups.len(), 1);
        locations.groups.pop().unwrap()
    };
    let (folder, observed) = inspect();
    let target = browser.locate(Place::folder(folder), observed);
    let other = browser.new_tab(target.window, Place::Home).unwrap();
    fs::rename(&file, dir.path().join("original")).unwrap();
    fs::write(&file, b"change").unwrap();
    fs::File::open(&file).unwrap().set_modified(mtime).unwrap();
    assert_eq!(browser.resolve(target.window), Some(other));
    let replacement = EntryId::read(&file).unwrap();
    assert_eq!(initial.stamp.length, replacement.stamp.length);
    assert_ne!(initial.stamp.inode, replacement.stamp.inode);
    let selection = &browser.tab_mut(target).unwrap().selected;
    assert_eq!(selection.get(&file), Some(&Selected::File(initial)));
    assert_ne!(selection.get(&file), Some(&Selected::File(replacement)));
    assert_eq!(
        selection.get(&stable),
        Some(&Selected::File(EntryId::read(&stable).unwrap()))
    );
    // A new, explicit request may select the replacement in the same tab.
    let (folder, observed) = inspect();
    assert_eq!(browser.locate(Place::folder(folder), observed), target);
    assert_eq!(
        browser.tab_mut(target).unwrap().selected.get(&file),
        Some(&Selected::File(replacement))
    );
}

#[test]
fn only_the_entry_in_the_replaced_parent_loses_selection() {
    let root = tempdir().unwrap();
    let a = root.path().join("selected");
    let b = root.path().join("substitute");
    let previous = root.path().join("previous");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let item = a.join("item");
    let stable = root.path().join("stable");
    fs::write(&item, "shared contents").unwrap();
    fs::write(&stable, "other contents").unwrap();
    fs::hard_link(&item, b.join("item")).unwrap();
    let mut observed = Locations::inspect([item.clone(), stable.clone()], false);
    let selected: Selection = observed
        .groups
        .drain(..)
        .flat_map(|(_, files)| files)
        .collect();
    fs::rename(&a, &previous).unwrap();
    fs::rename(&b, &a).unwrap();
    let now = EntryId::read(&item).unwrap();
    let old = selected[&item].entry();
    assert_eq!(old.stamp, now.stamp);
    assert_ne!(old.parent, now.parent);
    assert!(!selected[&item].matches(now, None));
    assert!(selected[&stable].matches(EntryId::read(&stable).unwrap(), None));
    assert!(old.verify(&item).is_err());
    assert!(old.metadata(&item).is_err());
    assert_eq!(now.metadata(&item).unwrap().len(), now.stamp.length);
}

#[test]
fn a_recycled_selection_includes_the_record_and_restore_directory() {
    let root = tempdir().unwrap();
    let folder = root.path().join("folder");
    let previous = root.path().join("previous");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("file");
    fs::write(&file, "test").unwrap();
    let trash = Trash::in_data_dir(&root.path().join("data"));
    let entry = trash.put(&file, Stamp::read(&file).unwrap()).unwrap();
    let id = entry.payload_id();
    let chosen = Selected::Recycled(Box::new(entry));
    let reread = || trash.entries().unwrap().pop().unwrap();
    assert!(chosen.matches(id, Some(&reread())));
    assert!(!chosen.matches(id, None));
    fs::rename(&folder, &previous).unwrap();
    fs::create_dir(&folder).unwrap();
    let moved = reread();
    assert_eq!(moved.payload_id(), id);
    assert!(!chosen.matches(id, Some(&moved)));
    fs::remove_dir(&folder).unwrap();
    fs::rename(previous, folder).unwrap();
    let record = fs::read_dir(trash.root().join("info"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let copy = root.path().join("record");
    fs::copy(&record, &copy).unwrap();
    fs::rename(copy, record).unwrap();
    let rewritten = reread();
    assert_eq!(rewritten.payload_id(), id);
    assert!(!chosen.matches(id, Some(&rewritten)));
}

#[test]
fn scope_reuses_a_directory_even_in_another_window_and_pane() {
    let d = tempdir().unwrap();
    let a = d.path().join("a");
    let b = d.path().join("b");
    let c = d.path().join("c");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(a.join("1"), "a").unwrap();
    fs::write(a.join("2"), "b").unwrap();
    fs::write(b.join("3"), "c").unwrap();
    let mut browser = Browser::default();
    let mut locations = Locations::inspect(
        [
            a.join("2"),
            a.join("1"),
            b.join("3"),
            a.join("2"),
            c.clone(),
        ],
        false,
    );
    assert_eq!(locations.groups.len(), 2);
    assert_eq!(locations.missing, [c]);
    let (path, items) = locations.groups.remove(0);
    let t = browser.locate(Place::folder(path), items.clone());
    assert_eq!(browser.tab_mut(t).unwrap().selected.len(), 2);
    browser.toggle_split(t.window);
    let right = browser.resolve(t.window).unwrap();
    browser.tab_mut(right).unwrap().visit(Place::folder(&b));
    let second = browser.new_window(Place::Home);
    assert_eq!(browser.locate(Place::folder(&a), items.clone()), t);
    assert_eq!(browser.locate(Place::folder(&a), items), t);
    assert_eq!(browser.locate(Place::folder(&b), Selection::new()), right);
    assert_eq!(browser.windows.len(), 2);
    assert_eq!(browser.window(t.window).unwrap().pane().tabs.len(), 1);
    assert_eq!(
        browser.window(second.window).unwrap().pane().tab().place,
        Place::Home
    );
}
#[test]
fn active_tab_survives_reordering_close_reopen_and_split_merge() {
    let mut b = Browser::default();
    let start = b.new_window(Place::Home);
    let docs = b.new_tab(start.window, Place::folder("/docs")).unwrap();
    let photos = b.new_tab(start.window, Place::folder("/photos")).unwrap();
    let pane = b.window_mut(start.window).unwrap().pane_mut();
    assert!(pane.reorder(start.tab, 2));
    assert_eq!(pane.tab().id, photos.tab);
    assert!(pane.close(docs.tab));
    assert_eq!(pane.tab().id, photos.tab);
    assert!(pane.reopen());
    assert_eq!(pane.tab().id, docs.tab);
    assert_eq!(b.toggle_split(start.window), Some(1));
    let second = b.resolve(start.window).unwrap();
    assert_ne!(second.tab, docs.tab);
    assert_eq!(b.toggle_split(start.window), Some(0));
    let joined = b.window(start.window).unwrap().pane();
    assert_eq!(joined.tabs.len(), 4);
    assert_eq!(joined.tab().id, second.tab);
    b.validate().unwrap();
}
#[test]
fn directory_rereads_belong_to_a_visible_tab_and_do_not_survive_login() {
    use sky_harbor::fs_ops::DirectoryId;
    let root = tempdir().unwrap();
    let folder = root.path().join("here");
    fs::create_dir(&folder).unwrap();
    let place = Place::folder(&folder);
    let id = DirectoryId::read(&folder).unwrap();
    let mut b = Browser::default();
    let first = b.new_window(place.clone());
    assert!(b.observe_directory(first, &place, id));
    let home = b.new_tab(first.window, Place::Home).unwrap();
    assert!(!b.observe_directory(first, &place, id));
    assert!(!b.observe_directory(home, &place, id));
    assert!(!b.observe_directory(home, &Place::Home, id));
    let window = b.window_mut(first.window).unwrap();
    assert!(window.pane_mut().activate(first.tab));
    fs::rename(&folder, root.path().join("original")).unwrap();
    fs::create_dir(&folder).unwrap();
    let other = DirectoryId::read(&folder).unwrap();
    assert_ne!(id, other);
    assert!(!b.observe_directory(first, &place, other));
    assert_eq!(b.tab_mut(first).unwrap().expected_directory(), Some(id));
    b.toggle_split(first.window).unwrap();
    let right = b.resolve(first.window).unwrap();
    assert_ne!(first.tab, right.tab);
    assert_eq!(b.tab_mut(right).unwrap().expected_directory(), Some(id));
    assert!(!b.observe_directory(right, &place, other));
    b.tab_mut(right).unwrap().forget_directory();
    assert!(b.observe_directory(right, &place, other));
    assert_eq!(b.tab_mut(first).unwrap().expected_directory(), Some(id));
    let mut session = b.session_snapshot();
    let observed = |b: &mut Browser, t| b.tab_mut(t).unwrap().expected_directory();
    assert_eq!(observed(&mut session, first), None);
    let json = serde_json::to_vec(&b).unwrap();
    let mut after: Browser = serde_json::from_slice(&json).unwrap();
    for target in [first, right] {
        assert_eq!(observed(&mut after, target), None);
    }
    let left = &mut b.window_mut(first.window).unwrap().panes[0];
    assert!(left.close(first.tab));
    assert!(left.reopen());
    assert_eq!(left.tab().expected_directory(), Some(id));
    b.validate().unwrap();
}

#[test]
fn directory_guards_follow_explicit_navigation_and_completed_moves() {
    use sky_harbor::fs_ops::DirectoryId;
    let root = tempdir().unwrap();
    let here = root.path().join("here");
    let other = root.path().join("other");
    let moved = root.path().join("moved");
    fs::create_dir(&here).unwrap();
    fs::create_dir(&other).unwrap();
    let id = DirectoryId::read(&here).unwrap();
    let next = DirectoryId::read(&other).unwrap();
    let place = Place::folder(&here);
    let mut b = Browser::default();
    let target = b.new_window(place.clone());
    assert!(b.observe_directory(target, &place, id));
    b.tab_mut(target).unwrap().visit(Place::folder(&other));
    assert!(!b.observe_directory(target, &place, id));
    assert!(b.observe_directory(target, &Place::folder(&other), next));
    assert!(b.tab_mut(target).unwrap().go_back());
    assert!(b.tab_mut(target).unwrap().expected_directory().is_none());
    assert!(b.observe_directory(target, &place, id));
    assert!(b.tab_mut(target).unwrap().go_forward());
    assert!(b.tab_mut(target).unwrap().expected_directory().is_none());
    assert!(b.tab_mut(target).unwrap().go_back());
    assert!(b.observe_directory(target, &place, id));
    b.tab_mut(target).unwrap().visit(place.clone());
    assert!(b.tab_mut(target).unwrap().expected_directory().is_none());
    assert!(b.observe_directory(target, &place, id));
    assert_eq!(b.locate(place.clone(), Selection::new()), target);
    assert!(b.tab_mut(target).unwrap().expected_directory().is_none());
    assert!(b.observe_directory(target, &place, id));
    let unrelated = [(other, root.path().join("away"))].into();
    b.moved(&unrelated, |p| Place::folder(p));
    assert_eq!(b.tab_mut(target).unwrap().expected_directory(), Some(id));
    fs::rename(&here, &moved).unwrap();
    b.moved(&[(here, moved.clone())].into(), |p| Place::folder(p));
    assert_eq!(b.tab_mut(target).unwrap().place, Place::folder(&moved));
    assert!(b.tab_mut(target).unwrap().expected_directory().is_none());
    assert!(!b.observe_directory(target, &place, id));
    assert!(b.observe_directory(target, &Place::folder(moved), id));
}

#[test]
fn history_clears_stale_selection_and_branches_after_back() {
    let mut b = Browser::default();
    let t = b.new_window(Place::Home);
    let tab = b.tab_mut(t).unwrap();
    tab.visit(Place::folder("/a"));
    tab.selected.insert("/a/b".into(), sample_selection());
    tab.query = "xxx".into();
    tab.visit(Place::folder("/b"));
    assert!(tab.selected.is_empty());
    assert!(tab.query.is_empty());
    assert!(tab.go_back());
    assert!(tab.go_forward());
    assert!(tab.go_back());
    tab.visit(Place::folder("/c"));
    assert!(!tab.go_forward());
    assert_eq!(tab.place.parent().unwrap(), Place::folder("/"));
}
#[test]
fn session_preserves_raw_directories_and_rejects_invalid_indices_and_versions() {
    let d = tempdir().unwrap();
    let state = d.path().join("data/session.json");
    let path = d.path().join(OsString::from_vec(vec![0xff, 32, 10]));
    let mut b = Browser::default();
    let t = b.new_window(Place::folder(path.clone()));
    b.tab_mut(t).unwrap().view = View::Icons;
    b.resume_on_launch = true;
    b.save(&state).unwrap();
    assert_eq!(fs::metadata(&state).unwrap().mode() & 0o777, 0o600);
    let copy = Browser::restore(&state).unwrap();
    assert!(copy.resume_on_launch);
    assert_eq!(
        copy.windows[0].pane().tab().place.path(),
        Some(path.as_path())
    );
    assert_eq!(copy.windows[0].pane().tab().view, View::Icons);
    let original = fs::read(&state).unwrap();
    let mut invalid: serde_json::Value = serde_json::from_slice(&original).unwrap();
    invalid["windows"][0]["panes"][0]["current"] = serde_json::json!(99);
    for bad in [
        serde_json::to_vec(&invalid).unwrap(),
        br#"{"version":900}"#.to_vec(),
        vec![0xff],
    ] {
        fs::write(&state, &bad).unwrap();
        assert!(Browser::restore(&state).is_err());
        assert!(b.save(&state).is_err());
        assert_eq!(fs::read(&state).unwrap(), bad)
    }
}
#[test]
fn same_named_replacement_volume_does_not_reuse_an_offline_tab() {
    let mut b = Browser::default();
    let place = |uuid: &str| Place::Directory {
        path: PathBuf::from("/run/media/test/folder"),
        volume: Some(VolumeRef {
            root: "/run/media/test".into(),
            uuid: uuid.into(),
        }),
    };
    let previous = b.new_window(place("volume-A"));
    let other = b.locate(place("volume-B"), Selection::new());
    assert_ne!(previous, other);
    assert_eq!(b.tab_mut(previous).unwrap().place, place("volume-A"));
    assert!(
        b.window_mut(previous.window)
            .unwrap()
            .pane_mut()
            .activate(previous.tab)
    );
    assert_eq!(b.locate(place("volume-B"), Selection::new()), other);
}
#[test]
fn failed_state_transaction_leaves_last_saved_version_untouched() {
    let d = tempdir().unwrap();
    let file = d.path().join("records.json");
    storage::write(&file, &vec![9u8, 1]).unwrap();
    let result = storage::transaction(&file, |v: &mut Vec<u8>| {
        v.clear();
        Err::<(), _>(std::io::Error::other("injected fault"))
    });
    assert!(result.is_err());
    assert_eq!(storage::load::<Vec<u8>>(&file).unwrap().unwrap(), [9, 1]);
}

#[test]
fn published_moves_update_selection_history_and_closed_tabs_without_rebinding_an_offline_card() {
    let mut b = Browser::default();
    let target = b.new_window(Place::folder("/old/source"));
    let w = target.window;
    let item = b.tab_mut(target).unwrap();
    item.visit(Place::folder("/old/source/photos"));
    let seen = sample_selection();
    item.selected
        .insert(PathBuf::from("/old/source/photos/pic"), seen.clone());
    let closed = b.new_tab(w, Place::folder("/old/source/docs")).unwrap();
    b.window_mut(w).unwrap().pane_mut().close(closed.tab);
    let offline = Place::Directory {
        path: "/old/source/photos".into(),
        volume: Some(VolumeRef {
            uuid: "other".into(),
            root: "/old".into(),
        }),
    };
    let other = b.new_window(offline.clone());
    b.moved(
        &[(PathBuf::from("/old/source"), PathBuf::from("/new/place"))].into(),
        |p| Place::folder(p),
    );
    let tab = b.tab_mut(target).unwrap();
    assert_eq!(tab.place, Place::folder("/new/place/photos"));
    assert_eq!(
        tab.selected,
        [(PathBuf::from("/new/place/photos/pic"), seen)].into()
    );
    assert!(tab.go_back());
    assert_eq!(tab.place, Place::folder("/new/place"));
    assert_eq!(b.tab_mut(other).unwrap().place, offline);
    let pane = b.window_mut(w).unwrap().pane_mut();
    assert!(pane.reopen());
    assert_eq!(pane.tab().place, Place::folder("/new/place/docs"));
    b.validate().unwrap()
}

#[test]
fn sending_locations_to_mirror_is_explicit_and_survives_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("session.json");
    let mut old = serde_json::to_value(Browser::default()).unwrap();
    old.as_object_mut().unwrap().remove("mirror_locate");
    storage::write(&path, &old).unwrap();
    let mut browser = Browser::restore(&path).unwrap();
    assert!(!browser.mirror_locate);
    browser.mirror_locate = true;
    browser.save(&path).unwrap();
    assert!(Browser::restore(&path).unwrap().mirror_locate);
    assert!(!Browser::restore(&path).unwrap().resume_on_launch);
}

#[test]
fn last_tab_of_either_split_reopens_with_state_and_earlier_history() {
    for index in 0..2 {
        let mut b = Browser::default();
        let id = b.new_window(Place::folder("/assets")).window;
        b.toggle_split(id);
        b.window_mut(id).unwrap().focus(index);
        let to_close = b.resolve(id).unwrap();
        let current = b.tab_mut(to_close).unwrap();
        current.visit(Place::folder("/project"));
        current.query = "test".into();
        current.view = View::Icons;
        let early = b.new_tab(id, Place::folder("/download")).unwrap();
        let w = b.window_mut(id).unwrap();
        assert_eq!(w.close_tab(index, early.tab), CloseTab::Closed);
        assert_eq!(w.close_tab(index, early.tab), CloseTab::Missing);
        assert_eq!(w.close_tab(2, to_close.tab), CloseTab::Missing);
        w.focus(1 - index);
        let keep = w.pane().tab().id;
        assert_eq!(w.close_tab(index, to_close.tab), CloseTab::Closed);
        assert_eq!(w.panes.len(), 1);
        assert_eq!(w.pane().tab().id, keep);
        assert_eq!(w.close_tab(0, keep), CloseTab::LastInWindow);
        assert!(w.pane_mut().reopen());
        assert_eq!(w.pane().tab().id, to_close.tab);
        assert_eq!(w.pane().tab().query, "test");
        assert_eq!(w.pane().tab().view, View::Icons);
        assert!(w.pane_mut().tab_mut().go_back());
        assert_eq!(w.pane().tab().place, Place::folder("/assets"));
        assert!(w.pane_mut().reopen());
        assert_eq!(w.pane().tab().id, early.tab);
        assert!(!w.pane_mut().reopen());
        b.validate().unwrap();
    }
}

#[test]
fn repeated_split_closures_keep_a_bounded_reopen_history() {
    let mut b = Browser::default();
    let id = b.new_window(Place::Home).window;
    let mut order = vec![];
    for _ in 0..35 {
        b.toggle_split(id);
        let t = b.resolve(id).unwrap();
        order.push(t.tab);
        assert_eq!(
            b.window_mut(id).unwrap().close_tab(t.pane, t.tab),
            CloseTab::Closed
        );
    }
    let p = b.window_mut(id).unwrap().pane_mut();
    for expected in order.iter().rev().take(20) {
        assert!(p.reopen());
        assert_eq!(p.tab().id, *expected);
    }
    assert!(!p.reopen());
    b.validate().unwrap();
}

#[test]
fn login_snapshot_copies_only_persisted_fields_and_keeps_volume_identity() {
    let mut b = Browser::default();
    assert!(!b.only_home());
    let first = b.new_window(Place::Home);
    assert!(b.only_home());
    let tab = b.tab_mut(first).unwrap();
    tab.visit(Place::folder("/project"));
    tab.selected
        .insert("/project/large-selection".into(), sample_selection());
    tab.query = "private".to_string();
    tab.show_hidden = true;
    tab.view = View::Icons;
    assert!(!b.only_home());
    let assets = b.new_window(Place::folder("/assets"));
    let preview = b.new_tab(assets.window, Place::folder("/preview")).unwrap();
    let discarded = b.new_tab(assets.window, Place::Trash).unwrap();
    assert!(
        b.window_mut(assets.window)
            .unwrap()
            .pane_mut()
            .close(discarded.tab)
    );
    let downloads = b.new_window(Place::folder("/downloads"));
    let removable = Place::Directory {
        path: "/media/synthetic/normal".into(),
        volume: Some(VolumeRef {
            root: "/media/synthetic".into(),
            uuid: "synthetic-id".into(),
        }),
    };
    b.new_tab(downloads.window, removable.clone()).unwrap();
    b.active = Some(assets.window);
    b.resume_on_launch = true;
    b.labels_expanded = false;
    b.mirror_locate = true;
    let mut snapshot = b.session_snapshot();
    snapshot.validate().unwrap();
    assert_eq!(
        serde_json::to_vec(&snapshot).unwrap(),
        serde_json::to_vec(&b).unwrap()
    );
    let stored = snapshot.tab_mut(first).unwrap();
    assert!(stored.query.is_empty() && stored.selected.is_empty() && !stored.can_back());
    let pane = snapshot.window_mut(assets.window).unwrap().pane_mut();
    assert_eq!(pane.tab().id, preview.tab);
    assert!(!pane.reopen());
    assert_eq!(
        snapshot
            .window(downloads.window)
            .unwrap()
            .pane()
            .tab()
            .place,
        removable
    );
    assert!(b.tab_mut(first).unwrap().can_back());
    assert!(b.window_mut(assets.window).unwrap().pane_mut().reopen());
    assert_eq!(snapshot.windows.len(), 3);
    snapshot.close_window(downloads.window);
    snapshot.validate().unwrap();
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(b.windows.len(), 3);
}

#[test]
fn local_resume_keeps_the_live_home_and_remaps_colliding_saved_ids() {
    let mut live = Browser::default();
    let home = live.new_window(Place::Home);
    live.tab_mut(home).unwrap().visit(Place::Trash);
    assert!(live.tab_mut(home).unwrap().go_back());
    let closed = live.new_tab(home.window, Place::Home).unwrap();
    assert_eq!(
        live.window_mut(home.window)
            .unwrap()
            .close_tab(0, closed.tab),
        CloseTab::Closed
    );
    live.resume_on_launch = true;
    live.mirror_locate = true;
    live.labels_expanded = false;

    let mut previous = Browser::default();
    let first = previous.new_window(Place::Trash);
    assert_eq!(home, first);
    previous.new_tab(first.window, Place::Home).unwrap();
    previous.toggle_split(first.window).unwrap();
    let second = previous.new_window(Place::Trash);
    previous.tab_mut(second).unwrap().show_hidden = true;
    previous.active = Some(first.window);

    let ids = live.resume_beside_home(&previous).unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(live.active, Some(ids[0]));
    assert_eq!(live.resolve(home.window), Some(home));
    let restored = live.window(ids[0]).unwrap();
    assert_eq!(restored.active, 1);
    assert_eq!(restored.panes[0].current, 1);
    assert_eq!(restored.panes[0].tabs[0].place, Place::Trash);
    assert!(live.window(ids[1]).unwrap().pane().tab().show_hidden);
    assert!(live.resume_on_launch && live.mirror_locate && !live.labels_expanded);
    assert!(live.tab_mut(home).unwrap().go_forward());
    assert!(live.window_mut(home.window).unwrap().pane_mut().reopen());
    assert_eq!(live.resolve(home.window), Some(closed));
    live.new_window(Place::Home);
    live.validate().unwrap();
    assert_eq!(previous.resolve(second.window), Some(second));
}

#[test]
fn local_resume_refuses_an_extra_window_without_partially_importing_tabs() {
    let mut live = Browser::default();
    let home = live.new_window(Place::Home);
    let mut previous = Browser::default();
    for _ in 0..64 {
        previous.new_window(Place::Trash);
    }
    previous.validate().unwrap();
    assert!(live.resume_beside_home(&previous).is_err());
    assert_eq!(live.replaceable_home(), Some(home));
    assert_eq!(live.new_tab(home.window, Place::Trash).unwrap().tab, 3);
    previous.windows.pop();
    previous.active = Some(previous.windows[0].id);
    assert!(live.resume_beside_home(&previous).is_err());
    assert_eq!(live.windows.len(), 1);
    assert_eq!(live.window(home.window).unwrap().pane().tabs.len(), 2);
    live.validate().unwrap();

    let mut boundary = Browser::default();
    boundary.new_window(Place::Home);
    assert_eq!(boundary.resume_beside_home(&previous).unwrap().len(), 63);
    assert_eq!(boundary.windows.len(), 64);
    boundary.validate().unwrap();
}

#[test]
fn a_workspace_may_replace_only_a_fresh_home_tab() {
    let mut browser = Browser::default();
    assert_eq!(browser.replaceable_home(), None);
    let home = browser.new_window(Place::Home);
    assert_eq!(browser.replaceable_home(), Some(home));

    browser.tab_mut(home).unwrap().view = View::Icons;
    assert_eq!(browser.replaceable_home(), None);
    browser.tab_mut(home).unwrap().view = View::List;
    browser.tab_mut(home).unwrap().show_hidden = true;
    assert_eq!(browser.replaceable_home(), None);
    browser.tab_mut(home).unwrap().show_hidden = false;
    assert_eq!(browser.replaceable_home(), Some(home));

    let tab = browser.tab_mut(home).unwrap();
    tab.query.push_str("project");
    assert_eq!(browser.replaceable_home(), None);
    let tab = browser.tab_mut(home).unwrap();
    tab.query.clear();
    tab.selected.insert("/draft".into(), sample_selection());
    assert_eq!(browser.replaceable_home(), None);
    browser.tab_mut(home).unwrap().selected.clear();
    assert_eq!(browser.replaceable_home(), Some(home));

    browser.toggle_split(home.window).unwrap();
    assert_eq!(browser.replaceable_home(), None);
    browser.toggle_split(home.window).unwrap();
    assert_eq!(browser.replaceable_home(), None);
}

#[test]
fn returning_home_keeps_both_directions_of_navigation_available() {
    let mut browser = Browser::default();
    let home = browser.new_window(Place::Home);
    browser.tab_mut(home).unwrap().visit(Place::Trash);
    assert_eq!(browser.replaceable_home(), None);
    assert!(browser.tab_mut(home).unwrap().go_back());
    assert!(browser.only_home());
    assert_eq!(browser.replaceable_home(), None);
    assert!(browser.tab_mut(home).unwrap().go_forward());
    browser.tab_mut(home).unwrap().visit(Place::Home);
    assert!(browser.only_home());
    assert_eq!(browser.replaceable_home(), None);
    assert!(browser.tab_mut(home).unwrap().go_back());
    assert_eq!(browser.tab_mut(home).unwrap().place, Place::Trash);
}

#[test]
fn a_home_page_with_a_reopenable_tab_is_not_disposable() {
    let mut browser = Browser::default();
    let home = browser.new_window(Place::Home);
    let extra = browser.new_tab(home.window, Place::Home).unwrap();
    let window = browser.window_mut(home.window).unwrap();
    assert_eq!(window.close_tab(0, extra.tab), CloseTab::Closed);
    assert!(browser.only_home());
    assert_eq!(browser.replaceable_home(), None);
    assert!(browser.window_mut(home.window).unwrap().pane_mut().reopen());
    assert_eq!(browser.resolve(home.window), Some(extra));
}

#[test]
fn a_home_tab_with_other_pages_is_not_an_empty_start_page() {
    let mut b = Browser::default();
    let first = b.new_window(Place::Home);
    assert!(b.only_home());
    let new = b.new_tab(first.window, Place::Home).unwrap();
    assert!(!b.only_home());
    assert!(
        b.window_mut(first.window)
            .unwrap()
            .pane_mut()
            .close(new.tab)
    );
    assert!(b.only_home());
    b.toggle_split(first.window).unwrap();
    assert!(!b.only_home());
    let mut pair = Browser::default();
    pair.new_window(Place::Home);
    pair.new_window(Place::Home);
    assert!(!pair.only_home());
}
