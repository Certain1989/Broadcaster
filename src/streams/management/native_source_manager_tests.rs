// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Real manager, private SQLite service, and physical XTest keys (not signal emission).
use super::native_navigation_test_support::{find_view, inject, spin};
use super::*;
use crate::{application::TvApplication, streams::storage::Storage};
use rusqlite::params;
use std::{
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

struct Fixture {
    dir: PathBuf,
    storage: Storage,
    ids: Vec<String>,
}
impl Fixture {
    fn new(count: usize) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "broadcaster-source-manager-{}",
            uuid::Uuid::new_v4()
        ));
        let storage = Storage::at(dir.join("test.sqlite3"));
        storage.initialize().expect("private SQLite schema");
        let mut ids = Vec::new();
        {
            let conn = storage.connect().expect("validated schema");
            for i in 0..count {
                let id = uuid::Uuid::new_v4().to_string();
                let path = dir.join(format!("playlist-{i}.m3u"));
                fs::write(
                    &path,
                    "#EXTM3U\n#EXTINF:-1,Fixture\nhttps://example.invalid/stream\n",
                )
                .expect("fabricated local M3U");
                conn.execute(
                    "INSERT INTO iptv_sources (id,name,origin_kind,origin_locator,enabled,source_order,created_at,updated_at) \
                     VALUES (?1,?2,'local_file',?3,1,?4,12345,12345)",
                    params![id, format!("Fixture {i}"), path.to_string_lossy().as_ref(), i as i64],
                ).expect("real database source");
                ids.push(id);
            }
        }
        Self { dir, storage, ids }
    }
    fn enabled(&self, id: &str) -> bool {
        self.storage
            .connect()
            .unwrap()
            .query_row(
                "SELECT enabled FROM iptv_sources WHERE id=?1",
                [id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn until(label: &str, mut predicate: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(10);
    while Instant::now() < limit {
        spin();
        if predicate() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("native SOURCE_MANAGER deadline: {label}");
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    fn visit(w: &gtk::Widget, out: &mut Vec<gtk::Widget>) {
        out.push(w.clone());
        let mut child = w.first_child();
        while let Some(c) = child {
            visit(&c, out);
            child = c.next_sibling();
        }
    }
    let mut all = Vec::new();
    visit(root, &mut all);
    all
}
fn manager_dialog(win: &crate::window::TvWindow) -> Option<adw::Dialog> {
    descendants(win.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<adw::Dialog>().ok())
        .find(|d| d.has_css_class("broadcaster-source-manager"))
}
struct Controls {
    row: gtk::ListBoxRow,
    enabled: gtk::Switch,
    buttons: Vec<gtk::Button>,
}
fn controls(list: &gtk::ListBox, index: i32) -> Option<Controls> {
    let row = list.row_at_index(index)?;
    let items = descendants(row.upcast_ref());
    let enabled = items
        .iter()
        .find_map(|w| w.clone().downcast::<gtk::Switch>().ok())?;
    let buttons = items
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .collect::<Vec<_>>();
    assert_eq!(
        buttons.len(),
        9,
        "seven source actions plus Programme Guide and Automatic Refresh"
    );
    assert_eq!(
        buttons[8].label().as_deref(),
        Some(gettext("Automatic Refresh").as_str()),
        "P1 automatic-refresh action follows the existing Guide action"
    );
    Some(Controls {
        row,
        enabled,
        buttons,
    })
}
fn open(
    view: &TvStreamsView,
    win: &crate::window::TvWindow,
    count: usize,
) -> (adw::Dialog, gtk::ListBox) {
    assert!(
        view.source_manager_test_manage_button().grab_focus(),
        "real toolbar manager entry"
    );
    inject("Return");
    until("real manager rows loaded", || {
        manager_dialog(win).is_some_and(|d| d.is_mapped())
            && view.source_manager_test_manager_list().is_some_and(|l| {
                (0..count).all(|i| l.row_at_index(i as i32).is_some())
                    && l.row_at_index(count as i32).is_none()
            })
    });
    (
        manager_dialog(win).unwrap(),
        view.source_manager_test_manager_list().unwrap(),
    )
}
fn back(dialog: &adw::Dialog, row: Option<&gtk::ListBoxRow>) {
    if let Some(row) = row {
        inject("XF86Back");
        assert!(row.has_focus(), "first physical Back -> owning row");
        assert!(dialog.is_mapped(), "first Back keeps manager open");
    }
    inject("XF86Back");
    until("second physical Back closes manager", || {
        !dialog.is_mapped()
    });
    assert!(dialog.parent().is_none(), "modal removed after Back");
}

fn run(count: usize, width: i32, height: i32, negative: bool) {
    adw::init().expect("native display");
    let resource =
        gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES)).unwrap();
    gio::resources_register(&resource);
    let fixture = Fixture::new(count);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("real SQLite service");

    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("application register");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real window page stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("real My Channels view");
    view.source_manager_install_test_service(service);

    let (dialog, list) = open(&view, &win, count);
    if count == 0 {
        assert!(list.row_at_index(0).is_none(), "real empty manager");
        back(&dialog, None);
        win.destroy();
        return;
    }
    let first = controls(&list, 0).unwrap();
    let last = controls(&list, count as i32 - 1).unwrap();
    assert!(!first.buttons[5].is_sensitive(), "first Move Up disabled");
    assert!(!last.buttons[6].is_sensitive(), "last Move Down disabled");
    assert!(first.row.grab_focus(), "row portal");
    // FOCUS_GRAPH owner report: a one-source manager trapped remote focus inside the
    // first card, making Add Playlist/Programme Guides/Close unreachable.
    let header = view.manager_header_add().expect("live Add Playlist header");
    inject("Up");
    assert!(
        header.has_focus(),
        "first row Up must enter the manager header"
    );
    // The owner reported that *all three* header actions were inaccessible.
    // Reach each with real remote keys instead of only grabbing their focus.
    let header_guides = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some(gettext("Programme Guides").as_str()))
        .expect("manager Programme Guides action");
    let header_backup = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some(gettext("Backup / Restore").as_str()))
        .expect("database manager backup/restore action");
    let header_close = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some(gettext("Close").as_str()))
        .expect("manager Close action");
    inject("Right");
    assert!(header_guides.has_focus(), "header Right must reach Guides");
    inject("Right");
    assert!(
        header_backup.has_focus(),
        "header Right must reach the new Backup / Restore action"
    );
    inject("Right");
    assert!(header_close.has_focus(), "header Right must reach Close");
    inject("Left");
    assert!(
        header_backup.has_focus(),
        "header Left must return to Backup / Restore"
    );
    inject("Left");
    assert!(
        header_guides.has_focus(),
        "header Left must return to Guides"
    );
    inject("Down");
    assert!(
        first.row.has_focus(),
        "header Down must return to first row"
    );
    inject("Return");
    assert!(
        first.enabled.has_focus(),
        "physical OK enters Switch, not activation"
    );
    assert!(first.enabled.is_active(), "portal did not mutate source");
    assert_eq!(view.manager_focus(), Some((fixture.ids[0].clone(), 0, 0)));
    if negative {
        assert_eq!(
            view.manager_focus().map(|(_, slot, _)| slot),
            Some(MANAGER_ROW),
            "SOURCE_MANAGER_EXPECTED_NEGATIVE_ORACLE: a real Switch focus cannot be portal slot 8"
        );
        unreachable!("test oracle did not reject incorrect expectation");
    }
    // Real source row: immediate inverse, then stale-hop invalidation after
    // unrelated external focus on Rename and Delete.
    assert!(first.buttons[1].grab_focus(), "Defaults");
    spin();
    inject("Down");
    assert!(first.buttons[4].has_focus(), "Defaults -> Delete");
    inject("Up");
    assert!(first.buttons[1].has_focus(), "Down/Up is reciprocal");
    assert!(first.buttons[1].grab_focus(), "prime stale Defaults hop");
    spin();
    inject("Down");
    assert!(first.buttons[4].has_focus());
    assert!(first.buttons[2].grab_focus(), "external Rename focus");
    spin();
    assert!(first.buttons[4].grab_focus(), "external Delete focus");
    spin();
    inject("Up");
    assert!(
        first.buttons[0].has_focus(),
        "SOURCE_DELETE_ACTION: fresh Delete -> Refresh, not stale Defaults"
    );
    back(&dialog, Some(&first.row));

    let (dialog, list) = open(&view, &win, count);
    let index = if count == 3 { 1 } else { 0 };
    let target = controls(&list, index).unwrap();
    assert!(target.row.grab_focus());
    inject("Return");
    assert!(target.enabled.has_focus());
    assert!(target.enabled.is_active());
    inject("space");
    let id = fixture.ids[index as usize].clone();
    until(
        "Switch persisted with restored same-UUID semantic slot",
        || {
            if fixture.enabled(&id) {
                return false;
            }
            controls(&list, index).is_some_and(|c| {
                !c.enabled.is_active()
                    && c.enabled.has_focus()
                    && view.manager_focus() == Some((id.clone(), 0, index))
            })
        },
    );
    until("old GTK row unmaps after async switch rebuild", || {
        !target.enabled.is_mapped()
    });
    for other in fixture.ids.iter().filter(|other| *other != &id) {
        assert!(fixture.enabled(other), "wrong-row source was mutated");
    }
    let reopened = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("fresh SQLite service reopen");
    assert!(
        !glib::MainContext::default()
            .block_on(reopened.source(&id))
            .unwrap()
            .enabled,
        "SOURCE_DISABLE_REOPEN persisted Switch must stay disabled after service reopen"
    );
    // SOURCE_DISABLE_TOGGLE/SOURCE_REENABLE_TOGGLE: perform the *inverse* native Switch change on the newly
    // rebound widget. The same persisted UUID and semantic Switch slot must
    // be retained across both asynchronous rebuilds and a fresh service read.
    let current = controls(&list, index).unwrap();
    assert!(current.enabled.has_focus(), "rebound switch retains focus");
    inject("space");
    until("Switch ON again with persisted row focus", || {
        fixture.enabled(&id)
            && controls(&list, index).is_some_and(|c| {
                c.enabled.is_active()
                    && c.enabled.has_focus()
                    && view.manager_focus() == Some((id.clone(), 0, index))
            })
    });
    until("old GTK Switch unmaps after inverse async rebuild", || {
        !current.enabled.is_mapped()
    });
    let reopened = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("SQLite service reopened after inverse toggle");
    assert!(
        glib::MainContext::default()
            .block_on(reopened.source(&id))
            .unwrap()
            .enabled,
        "NATIVE_FOCUS SOURCE_DISABLE_TOGGLE/SOURCE_REENABLE_TOGGLE source enabled state must survive roundtrip"
    );
    let restored = controls(&list, index).unwrap();
    back(&dialog, Some(&restored.row));
    win.destroy();
}

// NATIVE_FOCUS: prove that actual physical D-pad events traverse *different* persisted
// sources in the real manager, rather than just entering a test-selected row.
fn focus_navigation_assert_source_row(
    view: &TvStreamsView,
    win: &crate::window::TvWindow,
    row: &gtk::ListBoxRow,
    id: &str,
    index: i32,
) {
    assert!(
        row.is_mapped(),
        "NATIVE_FOCUS source row {index} remains mapped"
    );
    assert!(
        row.has_focus(),
        "NATIVE_FOCUS physical key must focus source row {index}"
    );
    let owner = gtk::prelude::GtkWindowExt::focus(win).expect("NATIVE_FOCUS window focus owner");
    assert_eq!(
        owner,
        row.clone().upcast::<gtk::Widget>(),
        "NATIVE_FOCUS focus must own the actual indexed source row"
    );
    assert_eq!(
        view.manager_focus(),
        Some((id.to_owned(), MANAGER_ROW, index)),
        "NATIVE_FOCUS focus record must match the persisted source UUID and row"
    );
}

fn native_source_rows(width: i32, height: i32, negative: bool) {
    adw::init().expect("native display");
    let resource =
        gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES)).unwrap();
    gio::resources_register(&resource);
    let fixture = Fixture::new(3);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("real three-source SQLite service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("application register");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real window page stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("real My Channels view");
    view.source_manager_install_test_service(service);

    // The existing SOURCE_MANAGER test already verifies physical Return on the real
    // manager launcher. Seed only its first row, not the middle/last.
    let (dialog, list) = open(&view, &win, 3);
    let rows = [0, 1, 2].map(|index| controls(&list, index).expect("bound source row"));
    assert!(rows[0].row.grab_focus(), "initial source-row portal");
    spin();
    for (index, row) in rows.iter().enumerate() {
        focus_navigation_assert_source_row(
            &view,
            &win,
            &row.row,
            &fixture.ids[index],
            index as i32,
        );
        if index != 2 {
            inject("Down");
        }
    }
    if negative {
        assert_eq!(
            view.manager_focus(),
            Some((fixture.ids[1].clone(), MANAGER_ROW, 1)),
            "NATIVE_FOCUS_EXPECTED_NEGATIVE_ORACLE: third source cannot masquerade as second"
        );
        unreachable!("NATIVE_FOCUS source identity negative oracle unexpectedly survived");
    }

    for index in (0..2).rev() {
        inject("Up");
        focus_navigation_assert_source_row(
            &view,
            &win,
            &rows[index].row,
            &fixture.ids[index],
            index as i32,
        );
    }
    // Enter real actions without clicking a switch, and return physically to
    // the row; source identity must remain stable across both action rows.
    inject("Return");
    assert!(rows[0].enabled.has_focus(), "source 0 Switch portal");
    assert_eq!(view.manager_focus(), Some((fixture.ids[0].clone(), 0, 0)));
    inject("Right");
    assert!(rows[0].buttons[0].has_focus(), "source 0 Refresh");
    inject("Right");
    assert!(rows[0].buttons[1].has_focus(), "source 0 Defaults");
    inject("Left");
    assert!(rows[0].buttons[0].has_focus(), "Defaults -> Refresh");
    inject("Left");
    assert!(rows[0].enabled.has_focus(), "Refresh -> Switch");
    inject("Left");
    focus_navigation_assert_source_row(&view, &win, &rows[0].row, &fixture.ids[0], 0);

    inject("Down");
    focus_navigation_assert_source_row(&view, &win, &rows[1].row, &fixture.ids[1], 1);
    inject("Return");
    assert!(rows[1].enabled.has_focus(), "source 1 must own Switch");
    assert_eq!(view.manager_focus(), Some((fixture.ids[1].clone(), 0, 1)));
    assert!(
        fixture.ids.iter().all(|id| fixture.enabled(id)),
        "pure navigation never mutates persisted enabled state"
    );
    inject("XF86Back");
    focus_navigation_assert_source_row(&view, &win, &rows[1].row, &fixture.ids[1], 1);
    back(&dialog, None);
    win.destroy();
}

// NATIVE_FOCUS SOURCE_GRID/SOURCE_MANAGER_GRID: traverse the entire two-line, real three-source GTK
// action grid without activating Delete/Refresh/Move. Disabled first/last
// movement edges are skipped by real XTest keys, not helper focus seeding.
fn native_source_grid(width: i32, height: i32, negative: bool) {
    adw::init().expect("native GTK display");
    let resource = gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES))
        .expect("application resources");
    gio::resources_register(&resource);
    let fixture = Fixture::new(3);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("private SQLite source service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("registered app");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real application page stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("actual My Channels view");
    view.source_manager_install_test_service(service);
    let (dialog, list) = open(&view, &win, 3);
    let rows = [0, 1, 2].map(|i| controls(&list, i).expect("bound SQLite source"));
    assert!(rows[0].row.grab_focus());
    spin();
    for (i, r) in rows.iter().enumerate() {
        focus_navigation_assert_source_row(&view, &win, &r.row, &fixture.ids[i], i as i32);
        inject("Return");
        assert!(r.enabled.has_focus(), "Return enters same-row Switch");
        // Upper line: Switch, Refresh, Defaults, Rename; all non-destructive
        // until explicit activation. Walk forward, back and across lines.
        for b in r.buttons.iter().take(3) {
            inject("Right");
            assert!(b.has_focus(), "upper right must stay with source {i}");
        }
        inject("Right");
        assert!(r.buttons[2].has_focus(), "upper-right edge does not escape");
        inject("Down");
        let lower_edge = if i == 2 { 5 } else { 6 };
        assert!(
            r.buttons[lower_edge].has_focus(),
            "lower right enabled edge"
        );
        if negative {
            assert!(
                r.buttons[5].has_focus(),
                "NATIVE_FOCUS_SOURCE_GRID_EXPECTED_NEGATIVE_ORACLE: disabled first Move Up must not own focus"
            );
            unreachable!("source-grid wrong-edge negative unexpectedly survived");
        }
        inject("Left");
        if i == 1 {
            assert!(r.buttons[5].has_focus(), "middle Move Down -> Move Up");
            inject("Left");
        }
        assert!(
            r.buttons[4].has_focus(),
            "nearest lower predecessor is Delete"
        );
        inject("Left");
        assert!(r.buttons[3].has_focus(), "Delete Left returns to Replace");
        inject("Left");
        focus_navigation_assert_source_row(&view, &win, &r.row, &fixture.ids[i], i as i32);
        if i < 2 {
            inject("Down");
        }
    }
    for i in (0..2).rev() {
        inject("Up");
        focus_navigation_assert_source_row(&view, &win, &rows[i].row, &fixture.ids[i], i as i32);
    }
    assert!(
        fixture.ids.iter().all(|id| fixture.enabled(id)),
        "pure grid navigation cannot toggle sources"
    );
    let actual_order: Vec<String> = fixture
        .storage
        .connect()
        .unwrap()
        .prepare("SELECT id FROM iptv_sources ORDER BY source_order")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        actual_order, fixture.ids,
        "grid traversal must not reorder any sources"
    );
    inject("XF86Back");
    until("manager dismissed after real row Back", || {
        !dialog.is_mapped()
    });
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_GRID/SOURCE_MANAGER_GRID actual source-manager two-line D-pad graph at 640"]
fn native_source_grid_640_480() {
    native_source_grid(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_GRID/SOURCE_MANAGER_GRID actual source-manager two-line D-pad graph at 1280"]
fn native_source_grid_1280_800() {
    native_source_grid(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_GRID wrong disabled movement edge must fail"]
fn native_source_grid_negative_edge() {
    native_source_grid(640, 480, true);
}

#[test]
#[ignore = "NATIVE_FOCUS genuine XTest source-row traversal, disposable SQLite"]
fn native_source_rows_640_480() {
    native_source_rows(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS genuine XTest source-row traversal, disposable SQLite"]
fn native_source_rows_1280_800() {
    native_source_rows(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS deliberately wrong source UUID/index must fail"]
fn native_negative_row_identity() {
    native_source_rows(640, 480, true);
}

// NATIVE_FOCUS SOURCE_REORDER/SOURCE_REORDER_GRAPH: actual 3-source SQLite order changes from native D-pad,
// with row/action focus restored by source UUID after each async rebuild.
// This complements, rather than replaces, SOURCE_MANAGER's switch and Back tests.
fn native_source_reorder(width: i32, height: i32, negative: bool) {
    adw::init().expect("native GTK display");
    let resource = gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES))
        .expect("resource");
    gio::resources_register(&resource);
    let fixture = Fixture::new(3);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("real SQLite source service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>).expect("register");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real application page stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("real My Channels");
    view.source_manager_install_test_service(service);
    let (dialog, list) = open(&view, &win, 3);
    let id = fixture.ids[1].clone();
    let orders = || {
        let conn = fixture.storage.connect().unwrap();
        let mut sql = conn
            .prepare("SELECT id FROM iptv_sources ORDER BY source_order")
            .unwrap();
        sql.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    assert_eq!(orders(), fixture.ids);
    let middle = controls(&list, 1).expect("bound middle source");
    assert!(middle.row.grab_focus());
    spin();
    inject("Return");
    assert!(middle.enabled.has_focus(), "physical OK enters Switch");
    inject("Right");
    assert!(middle.buttons[0].has_focus(), "Right enters real Refresh");
    inject("Down");
    assert!(middle.buttons[4].has_focus(), "Down enters real Delete row");
    inject("Right");
    assert!(
        middle.buttons[5].has_focus(),
        "Right enters enabled Move Up"
    );
    inject("Return");
    until("source moved up in real SQLite", || {
        orders()
            == [
                fixture.ids[1].clone(),
                fixture.ids[0].clone(),
                fixture.ids[2].clone(),
            ]
            && view
                .manager_focus()
                .is_some_and(|(source, _, index)| source == id && index == 0)
    });
    if negative {
        assert_eq!(
            orders()[0],
            fixture.ids[0],
            "NATIVE_FOCUS_SOURCE_REORDER_EXPECTED_NEGATIVE_ORACLE: unchanged source order"
        );
        unreachable!("NATIVE_FOCUS reorder negative must fail");
    }
    let first = controls(&list, 0).expect("rebound moved source");
    assert!(!middle.row.is_mapped(), "old GTK row unmapped after rebind");
    assert_eq!(view.manager_focus().unwrap().0, id);
    assert!(first.row.grab_focus(), "rebound source row");
    spin();
    inject("Return");
    assert!(first.enabled.has_focus());
    inject("Right");
    assert!(first.buttons[0].has_focus());
    inject("Down");
    assert!(
        first.buttons[4].has_focus(),
        "real Delete as lower row entry"
    );
    inject("Right");
    assert!(
        first.buttons[6].has_focus(),
        "disabled Move Up skipped to enabled Move Down"
    );
    inject("Return");
    until(
        "source moved back down in SQLite and focus identity restored",
        || {
            orders() == fixture.ids
                && view
                    .manager_focus()
                    .is_some_and(|(source, _, index)| source == id && index == 1)
        },
    );
    for id in &fixture.ids {
        assert!(
            fixture.enabled(id),
            "navigation/reorder must not toggle source"
        );
    }
    let rebound = controls(&list, 1).expect("restored middle source");
    back(&dialog, Some(&rebound.row));
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS mapped SQLite manager Move Up and Move Down 640x480"]
fn native_source_reorder_640_480() {
    native_source_reorder(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS mapped SQLite manager Move Up and Move Down 1280x800"]
fn native_source_reorder_1280_800() {
    native_source_reorder(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS deliberately false source order after physical Move Up"]
fn native_source_reorder_negative_order() {
    native_source_reorder(640, 480, true);
}

#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_0_640_480() {
    run(0, 640, 480, false);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_1_640_480() {
    run(1, 640, 480, false);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_3_640_480() {
    run(3, 640, 480, false);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_0_1280_800() {
    run(0, 1280, 800, false);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_1_1280_800() {
    run(1, 1280, 800, false);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_source_manager_3_1280_800() {
    run(3, 1280, 800, false);
}
#[test]
#[ignore = "intentionally broken real GTK oracle; CI must see RED"]
fn source_manager_native_negative_oracle() {
    run(1, 640, 480, true);
}

// NATIVE_FOCUS SOURCE_MODAL_HOME: differentiate real remote Back, native Escape, and remote Home
// across three fresh manager modal sessions, with no source mutation.
fn native_source_modal_semantics(width: i32, height: i32, negative: bool) {
    adw::init().expect("native GTK display");
    let resource =
        gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES)).unwrap();
    gio::resources_register(&resource);
    let fixture = Fixture::new(3);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("source-backed SQLite service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("registered app");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real application stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("actual My Channels view");
    view.source_manager_install_test_service(service);

    // Back from the action moves to the owning source row; a second Back
    // dismisses the dialog but leaves the original Streams page selected.
    let (back_dialog, back_list) = open(&view, &win, 3);
    let row = controls(&back_list, 1).expect("middle source");
    assert!(row.row.grab_focus());
    spin();
    inject("Return");
    assert!(row.enabled.has_focus(), "real middle source Switch");
    inject("XF86Back");
    focus_navigation_assert_source_row(&view, &win, &row.row, &fixture.ids[1], 1);
    assert!(back_dialog.is_mapped(), "first Back cannot close manager");
    inject("XF86Back");
    until("second Back dismisses source manager", || {
        !back_dialog.is_mapped()
    });
    assert_eq!(stack.visible_child_name().as_deref(), Some("streams"));

    // Escape is a GTK modal dismiss, not a global remote Home command.
    let (escape_dialog, escape_list) = open(&view, &win, 3);
    assert!(controls(&escape_list, 0).unwrap().row.grab_focus());
    spin();
    inject("Escape");
    until("Escape dismisses only manager modal", || {
        !escape_dialog.is_mapped()
    });
    assert_eq!(stack.visible_child_name().as_deref(), Some("streams"));

    // The actual remote Home key dismisses the modal and navigates to the
    // home Mediathek page. Distinguish it from Back and Escape explicitly.
    let (home_dialog, home_list) = open(&view, &win, 3);
    assert!(controls(&home_list, 2).unwrap().row.grab_focus());
    spin();
    inject("XF86HomePage");
    until("remote Home closes source modal", || {
        !home_dialog.is_mapped()
    });
    assert_eq!(stack.visible_child_name().as_deref(), Some("mediathek"));
    if negative {
        assert_eq!(
            stack.visible_child_name().as_deref(),
            Some("streams"),
            "NATIVE_FOCUS_SOURCE_MODAL_HOME_EXPECTED_NEGATIVE_ORACLE: Home must not behave like Back"
        );
        unreachable!(
            "NATIVE_FOCUS SOURCE_MODAL_HOME deliberate wrong Home oracle unexpectedly survived"
        );
    }
    assert!(fixture.ids.iter().all(|id| fixture.enabled(id)));
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MODAL_HOME real source modal Back Escape Home 640x480"]
fn native_source_modal_640_480() {
    native_source_modal_semantics(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MODAL_HOME real source modal Back Escape Home 1280x800"]
fn native_source_modal_1280_800() {
    native_source_modal_semantics(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MODAL_HOME deliberately false Home equals Back oracle"]
fn native_source_modal_negative_home() {
    native_source_modal_semantics(640, 480, true);
}

// Source-manager NATIVE_FOCUS batch: exercise the real mapped dialog sequence rather
// than invoking service callbacks or constructing detached buttons.
fn source_sheet(win: &crate::window::TvWindow, title: &str) -> Option<adw::Dialog> {
    descendants(win.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<adw::Dialog>().ok())
        .find(|dialog| dialog.is_mapped() && dialog.title() == title)
}

fn source_sheet_button(dialog: &adw::Dialog, text: &str) -> gtk::Button {
    descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some(text))
        .unwrap_or_else(|| panic!("NATIVE_FOCUS mapped {text} action in {}", dialog.title()))
}

fn source_sheet_entries(dialog: &adw::Dialog) -> Vec<gtk::Entry> {
    descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .collect()
}

fn source_action(
    win: &crate::window::TvWindow,
    list: &gtk::ListBox,
    index: i32,
    slot: usize,
    title: &str,
) -> adw::Dialog {
    let action = controls(list, index)
        .expect("source row before action")
        .buttons[slot]
        .clone();
    assert!(
        action.is_mapped() && action.grab_focus(),
        "mapped source action {slot}"
    );
    inject("Return");
    until(title, || source_sheet(win, title).is_some());
    source_sheet(win, title).expect("actual mapped dialog")
}

fn press_sheet(dialog: &adw::Dialog, name: &str) {
    let action = source_sheet_button(dialog, name);
    assert!(
        action.is_mapped() && action.grab_focus(),
        "mapped native {name}"
    );
    inject("Return");
}

fn source_fixture_window(
    count: usize,
    width: i32,
    height: i32,
) -> (
    Fixture,
    crate::window::TvWindow,
    TvStreamsView,
    adw::Dialog,
    gtk::ListBox,
) {
    adw::init().expect("native GTK display");
    let res = gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES))
        .expect("application GResource");
    gio::resources_register(&res);
    let fixture = Fixture::new(count);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("real SQLite-backed source service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("registered native application");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    let stack = descendants(win.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<adw::ViewStack>().ok())
        .expect("actual category stack");
    stack.set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("actual My Channels category");
    view.source_manager_install_test_service(service);
    let (dialog, list) = open(&view, &win, count);
    (fixture, win, view, dialog, list)
}

fn native_source_editors(width: i32, height: i32, negative: bool) {
    let (fixture, win, view, manager, list) = source_fixture_window(3, width, height);
    let first_id = fixture.ids[0].clone();
    let middle_id = fixture.ids[1].clone();
    let last_id = fixture.ids[2].clone();

    // SOURCE_RENAME_VALIDATION: source-qualified Rename has a validation failure that leaves
    // SQLite untouched, followed by a real save and asynchronously rebound
    // same-row action.  The physical key activates the actual dialog button.
    let rename = source_action(&win, &list, 0, 2, "Rename Source");
    let name = source_sheet_entries(&rename)
        .into_iter()
        .next()
        .expect("name entry");
    assert_eq!(name.text().as_str(), "Fixture 0");
    name.set_text("");
    press_sheet(&rename, "Save");
    assert!(rename.is_mapped(), "empty rename rejected by real dialog");
    assert_eq!(
        fixture.storage.get_source(&first_id).unwrap().name,
        "Fixture 0"
    );
    name.set_text("NATIVE_FOCUS native renamed source");
    press_sheet(&rename, "Save");
    until("source Rename persists and closes editor", || {
        !rename.is_mapped()
            && fixture
                .storage
                .get_source(&first_id)
                .is_ok_and(|source| source.name == "NATIVE_FOCUS native renamed source")
    });
    until("source Rename restores mapped same-source focus", || {
        controls(&list, 0).is_some_and(|row| {
            row.buttons[2].has_focus()
                || row.row.has_focus()
                || gtk::prelude::GtkWindowExt::focus(&win)
                    .is_some_and(|owner| owner.is_mapped() && row.row.is_ancestor(&owner))
        })
    });
    assert_eq!(
        fixture.storage.get_source(&middle_id).unwrap().name,
        "Fixture 1"
    );
    if negative {
        assert_eq!(
            fixture.storage.get_source(&middle_id).unwrap().name,
            "NATIVE_FOCUS native renamed source",
            "NATIVE_FOCUS_SOURCE_DIALOG_EXPECTED_NEGATIVE_ORACLE: rename may not mutate another UUID"
        );
    }

    // SOURCE_DEFAULTS_DIALOG: Defaults form is the production long-form scroll/Expander
    // with typed region fields. Invalid oversized code must not write;
    // valid code+label persists to a new SQLite connection and rebinds.
    let defaults = source_action(&win, &list, 1, 1, "Edit Source Defaults");
    let fields = source_sheet_entries(&defaults);
    assert!(fields.len() >= 2, "real advanced region code/name fields");
    let code = &fields[fields.len() - 2];
    let label = &fields[fields.len() - 1];
    code.set_text(&"A".repeat(65));
    press_sheet(&defaults, "Save");
    assert!(
        defaults.is_mapped(),
        "oversized region must not close defaults editor"
    );
    assert!(fixture
        .storage
        .get_source(&middle_id)
        .unwrap()
        .defaults
        .region
        .is_none());
    code.set_text("DE-BY");
    label.set_text("Bavaria");
    press_sheet(&defaults, "Save");
    until("persist Defaults and return to same source", || {
        !defaults.is_mapped()
            && fixture.storage.get_source(&middle_id).is_ok_and(|src| {
                src.defaults.region.as_ref().is_some_and(|region| {
                    region.code.as_deref() == Some("DE-BY")
                        && region.label.as_deref() == Some("Bavaria")
                })
            })
            && controls(&list, 1).is_some_and(|row| row.buttons[1].has_focus())
    });
    assert!(fixture
        .storage
        .get_source(&first_id)
        .unwrap()
        .defaults
        .region
        .is_none());

    // SOURCE_KEYBOARD and SOURCE_FILE_CHOOSER: Replace chooser must offer local/remote paths; an
    // invalid non-HTTP remote address must not alter a local source or
    // reach the network. Cancel returns to the populated source manager.
    let replace = source_action(&win, &list, 2, 3, "Replace Playlist");
    let local = source_sheet_button(&replace, "Reselect Local File");
    assert!(
        local.is_mapped() && local.is_sensitive(),
        "local chooser offered"
    );
    press_sheet(&replace, "Replace HTTP(S) URL");
    until("remote replace URL editor", || {
        source_sheet(&win, "Replace Playlist URL").is_some()
    });
    let replace_url = source_sheet(&win, "Replace Playlist URL").unwrap();
    let input = source_sheet_entries(&replace_url)
        .into_iter()
        .next()
        .expect("URL entry");
    input.set_text("file:///local-only.m3u");
    press_sheet(&replace_url, "Replace");
    assert!(replace_url.is_mapped(), "invalid URL retained in form");
    assert_eq!(
        fixture.storage.get_source(&last_id).unwrap().origin.kind,
        OriginKind::LocalFile,
        "invalid URL cannot mutate persisted local source"
    );
    press_sheet(&replace_url, "Cancel");
    until("URL editor Cancel", || !replace_url.is_mapped());
    assert!(manager.is_mapped());
    assert_eq!(
        fixture.storage.get_source(&last_id).unwrap().name,
        "Fixture 2"
    );

    // The source's nonnetwork Refresh remains a separate asynchronous
    // contract. These editor checks must not depend on whether the fixture
    // local file is sandbox-authorized by the runtime.
    let refresh = controls(&list, 0).unwrap().buttons[0].clone();
    assert!(refresh.is_mapped() && refresh.is_sensitive());
    assert!(fixture.storage.get_source(&first_id).is_ok());
    manager.close();
    until("source manager tear down", || !manager.is_mapped());
    view.source_manager_test_manage_button().grab_focus();
    win.destroy();
}

fn native_source_delete_ordinal(width: i32, height: i32, index: i32, negative: bool) {
    // Each ordinal runs on an independent 3-source SQLite fixture: a
    // removed row must neither mutate nor steal focus from a neighbour.
    let (fixture, win, _view, manager, list) = source_fixture_window(3, width, height);
    let removed_id = fixture.ids[index as usize].clone();
    let before = fixture
        .storage
        .get_source(&removed_id)
        .expect("source exists");
    let delete = source_action(&win, &list, index, 4, "Delete Source?");
    press_sheet(&delete, "Keep Source");
    until("Keep Source dismissed without mutation", || {
        !delete.is_mapped()
    });
    assert!(fixture.storage.get_source(&removed_id).is_ok());
    let delete = source_action(&win, &list, index, 4, "Delete Source?");
    press_sheet(&delete, "Delete Permanently");
    until("actual source delete and two-row rebind", || {
        !delete.is_mapped()
            && fixture.storage.get_source(&removed_id).is_err()
            && list.row_at_index(2).is_none()
            && list.row_at_index(1).is_some()
    });
    assert!(!before.name.is_empty());
    for surviving in &fixture.ids {
        if *surviving != removed_id {
            assert!(
                fixture.storage.get_source(surviving).is_ok(),
                "wrong UUID removed"
            );
        }
    }
    until("deleted row yields visible mapped manager focus", || {
        gtk::prelude::GtkWindowExt::focus(&win).is_some_and(|owner| owner.is_mapped())
    });
    assert!(manager.is_mapped(), "manager survives native deletion");
    if negative {
        assert!(
            fixture.storage.get_source(&removed_id).is_ok(),
            "NATIVE_FOCUS_SOURCE_DELETE_EXPECTED_NEGATIVE_ORACLE: confirmed removal must delete exact UUID"
        );
    }
    manager.close();
    until("manager removed after source deletion", || {
        !manager.is_mapped()
    });
    win.destroy();
}

// Connected SOURCE_DEFAULTS_DIALOG/SOURCE_RENAME_VALIDATION/SOURCE_KEYBOARD/KEYBOARD_CONFIRMATION regression: operate the production ON_SCREEN_KEYBOARD OSK
// through mapped launcher/buttons, not by emitting signal handlers. Every
// source ID is real SQLite and each modal belongs to an actual manager row.
fn osk_for_source_field(win: &crate::window::TvWindow, entry: &gtk::Entry) -> adw::Dialog {
    let parent = entry.parent().expect("editable row around real field");
    let launcher = descendants(&parent)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .find(|button| {
            button.icon_name().as_deref() == Some("input-keyboard-symbolic") && button.is_mapped()
        })
        .expect("mapped real OSK launcher beside editable");
    assert!(launcher.grab_focus(), "physical OSK launcher focus");
    inject("Return");
    until("real ON_SCREEN_KEYBOARD OSK opened", || {
        source_sheet(win, "On-screen keyboard").is_some()
    });
    let osk = source_sheet(win, "On-screen keyboard").unwrap();
    assert!(osk.has_css_class("osk-production"));
    osk
}

fn osk_key(osk: &adw::Dialog, key: &str) {
    press_sheet(osk, key);
    spin();
}

fn native_source_osk_forms(width: i32, height: i32, negative: bool) {
    crate::settings::TvSettings::get()
        .set_boolean("osk-enabled", true)
        .expect("test GSettings enables OSK");
    let (fixture, win, _view, manager, list) = source_fixture_window(3, width, height);
    let [first, middle, last] = [
        fixture.ids[0].clone(),
        fixture.ids[1].clone(),
        fixture.ids[2].clone(),
    ];

    // Rename: Cancel an edited draft without mutating the source, then
    // re-open and type a new name using actual ON_SCREEN_KEYBOARD key buttons/Done.
    let rename = source_action(&win, &list, 0, 2, "Rename Source");
    let name = source_sheet_entries(&rename)[0].clone();
    let osk = osk_for_source_field(&win, &name);
    osk_key(&osk, "Clear");
    osk_key(&osk, "q");
    let preview = source_sheet_entries(&osk)[0].clone();
    assert_eq!(preview.text().as_str(), "q");
    osk_key(&osk, "←");
    assert_eq!(preview.position(), 0, "real OSK caret left");
    osk_key(&osk, "→");
    assert_eq!(preview.position(), 1, "real OSK caret right");
    osk_key(&osk, "Cancel");
    until("ON_SCREEN_KEYBOARD Rename cancel", || !osk.is_mapped());
    assert_eq!(
        name.text().as_str(),
        "Fixture 0",
        "OSK Cancel preserves draft origin"
    );
    assert_eq!(
        fixture.storage.get_source(&first).unwrap().name,
        "Fixture 0"
    );
    let osk = osk_for_source_field(&win, &name);
    osk_key(&osk, "Clear");
    osk_key(&osk, "q");
    osk_key(&osk, "w");
    osk_key(&osk, "Done");
    until("ON_SCREEN_KEYBOARD Rename commits editable", || {
        !osk.is_mapped() && name.text().as_str() == "qw"
    });
    press_sheet(&rename, "Save");
    until(
        "ON_SCREEN_KEYBOARD Rename SQLite save and focus restoration",
        || {
            !rename.is_mapped()
                && fixture
                    .storage
                    .get_source(&first)
                    .is_ok_and(|s| s.name == "qw")
                && gtk::prelude::GtkWindowExt::focus(&win).is_some_and(|f| f.is_mapped())
        },
    );
    assert_eq!(
        fixture.storage.get_source(&middle).unwrap().name,
        "Fixture 1"
    );
    if negative {
        assert_eq!(
            fixture.storage.get_source(&middle).unwrap().name,
            "qw",
            "NATIVE_FOCUS_SOURCE_OSK_EXPECTED_NEGATIVE_ORACLE: OSK Rename must not target foreign UUID"
        );
    }

    // Advanced Defaults is a real expanded, scrollable form. Physical OSK
    // Done applies a separate draft to region code; native Save persists.
    let defaults = source_action(&win, &list, 1, 1, "Edit Source Defaults");
    let entries = source_sheet_entries(&defaults);
    let code = entries[entries.len() - 2].clone();
    let region_label = entries[entries.len() - 1].clone();
    assert!(code.grab_focus(), "advanced Defaults code focusable");
    spin();
    assert!(code.is_mapped(), "expanded real Defaults region code");
    let osk = osk_for_source_field(&win, &code);
    osk_key(&osk, "Clear");
    osk_key(&osk, "d");
    osk_key(&osk, "e");
    osk_key(&osk, "Done");
    until("ON_SCREEN_KEYBOARD region draft committed", || {
        !osk.is_mapped() && code.text().as_str() == "de"
    });
    region_label.set_text("Germany");
    press_sheet(&defaults, "Save");
    until("ON_SCREEN_KEYBOARD source region persisted", || {
        !defaults.is_mapped()
            && fixture.storage.get_source(&middle).is_ok_and(|s| {
                s.defaults.region.as_ref().is_some_and(|r| {
                    r.code.as_deref() == Some("de") && r.label.as_deref() == Some("Germany")
                })
            })
    });

    // Replace URL: ON_SCREEN_KEYBOARD's URL validator rejects a non-HTTP draft before any
    // network call or SQLite mutation, and Back/Cancel cannot commit it.
    let replace = source_action(&win, &list, 2, 3, "Replace Playlist");
    press_sheet(&replace, "Replace HTTP(S) URL");
    until("ON_SCREEN_KEYBOARD Replace URL editor", || {
        source_sheet(&win, "Replace Playlist URL").is_some()
    });
    let url = source_sheet(&win, "Replace Playlist URL").unwrap();
    let entry = source_sheet_entries(&url)[0].clone();
    let osk = osk_for_source_field(&win, &entry);
    let preview = source_sheet_entries(&osk)[0].clone();
    preview.set_text("file:///blocked.m3u");
    osk_key(&osk, "Done");
    assert!(
        osk.is_mapped(),
        "ON_SCREEN_KEYBOARD rejects non-HTTP URL without saving"
    );
    assert!(
        entry.text().is_empty(),
        "failed URL validator cannot write origin"
    );
    osk_key(&osk, "Cancel");
    until("ON_SCREEN_KEYBOARD URL cancel", || !osk.is_mapped());
    assert!(entry.text().is_empty());
    press_sheet(&url, "Cancel");
    until("ON_SCREEN_KEYBOARD replacement URL editor closed", || {
        !url.is_mapped()
    });
    assert_eq!(
        fixture.storage.get_source(&last).unwrap().origin.kind,
        OriginKind::LocalFile
    );
    assert!(
        manager.is_mapped(),
        "source manager remains after ON_SCREEN_KEYBOARD cancel"
    );
    manager.close();
    until("source manager closed after ON_SCREEN_KEYBOARD", || {
        !manager.is_mapped()
    });
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS real source Rename Defaults Replace ON_SCREEN_KEYBOARD OSK physical compact"]
fn native_source_osk_640_480() {
    native_source_osk_forms(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS real source Rename Defaults Replace ON_SCREEN_KEYBOARD OSK physical TV"]
fn native_source_osk_1280_800() {
    native_source_osk_forms(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS deliberate foreign UUID after real ON_SCREEN_KEYBOARD source Rename"]
fn native_source_osk_negative() {
    native_source_osk_forms(640, 480, true);
}

#[test]
#[ignore = "NATIVE_FOCUS source manager connected Rename/Defaults/Replace/Refresh, 640x480 XTest"]
fn native_source_editors_640_480() {
    native_source_editors(640, 480, false);
}

#[test]
#[ignore = "NATIVE_FOCUS source manager connected Rename/Defaults/Replace/Refresh, 1280x800 XTest"]
fn native_source_editors_1280_800() {
    native_source_editors(1280, 800, false);
}

#[test]
#[ignore = "NATIVE_FOCUS negative wrong UUID during mapped source Rename"]
fn native_source_editors_negative() {
    native_source_editors(640, 480, true);
}

#[test]
#[ignore = "NATIVE_FOCUS physical first-source Keep/Delete and focus fallback compact"]
fn native_source_delete_first_640_480() {
    native_source_delete_ordinal(640, 480, 0, false);
}
#[test]
#[ignore = "NATIVE_FOCUS physical middle-source Keep/Delete and focus fallback compact"]
fn native_source_delete_middle_640_480() {
    native_source_delete_ordinal(640, 480, 1, false);
}
#[test]
#[ignore = "NATIVE_FOCUS physical last-source Keep/Delete and focus fallback compact"]
fn native_source_delete_last_640_480() {
    native_source_delete_ordinal(640, 480, 2, false);
}
#[test]
#[ignore = "NATIVE_FOCUS physical first-source Keep/Delete and focus fallback TV"]
fn native_source_delete_first_1280_800() {
    native_source_delete_ordinal(1280, 800, 0, false);
}
#[test]
#[ignore = "NATIVE_FOCUS physical middle-source Keep/Delete and focus fallback TV"]
fn native_source_delete_middle_1280_800() {
    native_source_delete_ordinal(1280, 800, 1, false);
}
#[test]
#[ignore = "NATIVE_FOCUS physical last-source Keep/Delete and focus fallback TV"]
fn native_source_delete_last_1280_800() {
    native_source_delete_ordinal(1280, 800, 2, false);
}
#[test]
#[ignore = "NATIVE_FOCUS wrong persisted source deletion negative control"]
fn native_source_deletions_negative() {
    native_source_delete_ordinal(640, 480, 1, true);
}

// NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS: real painted source-manager upper/lower/confirm focus in two
// viewports. All navigation/confirm entry uses XTest, never fake GTK signals.
fn native_painted_manager(width: i32, height: i32, target: &str, negative: bool) {
    use crate::window::native_focus_navigation_tests::focus_navigation_painted_probe_physical_inverse;
    let (fixture, win, _view, manager, list) = source_fixture_window(3, width, height);
    // Fixed GTK animation setting avoids a stale X11 transition-frame capture.
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_enable_animations(false);
    }
    let css = gtk::CssProvider::new();
    css.load_from_resource("/io/github/Certain1989/Broadcaster/broadcaster.css");
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&win),
        &css,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    spin();
    let first = controls(&list, 0).expect("source 0 mapped controls");
    assert!(first.row.grab_focus());
    inject("Return");
    assert!(first.enabled.has_focus());
    inject("Right");
    let upper = &first.buttons[0];
    assert!(
        upper.has_focus() && upper.is_mapped(),
        "physical upper Refresh"
    );
    let upper_px = if target == "upper" {
        focus_navigation_painted_probe_physical_inverse(
            &win,
            upper.upcast_ref(),
            "SOURCE_MANAGER_PAINTED_FOCUS source Refresh upper",
            || inject("Left"),
            || inject("Right"),
        )
    } else {
        0
    };
    inject("Down");
    let lower = &first.buttons[4];
    assert!(
        lower.has_focus() && lower.is_mapped(),
        "physical lower Delete"
    );
    let lower_px = if target == "lower" {
        focus_navigation_painted_probe_physical_inverse(
            &win,
            lower.upcast_ref(),
            "SOURCE_MANAGER_PAINTED_FOCUS source Delete lower",
            || inject("Up"),
            || inject("Down"),
        )
    } else {
        0
    };
    // Open a *real* nested Delete dialog, but only ever activate Keep Source.
    inject("Return");
    until("nested source delete confirmation appears", || {
        source_sheet(&win, "Delete Source?").is_some_and(|d| d.is_mapped())
    });
    let confirm = source_sheet(&win, "Delete Source?").expect("real nested confirm");
    let safe = source_sheet_button(&confirm, "Keep Source");
    let destructive = source_sheet_button(&confirm, "Delete Permanently");
    // This initial GTK focus seed is limited to the existing modal's safe
    // action; subsequent movement and dismissal are physical XTest events.
    assert!(safe.grab_focus());
    spin();
    inject("Right");
    assert!(
        destructive.has_focus(),
        "native Right reaches real confirm action"
    );
    inject("Left");
    assert!(
        safe.has_focus(),
        "native Left restores non-destructive action"
    );
    // Render the safe, selected confirmation after first proving that the
    // destructive peer was reachable. Never press the destructive action.
    let confirm_px = if target == "confirm" {
        focus_navigation_painted_probe_physical_inverse(
            &win,
            safe.upcast_ref(),
            "SOURCE_MANAGER_PAINTED_FOCUS nested Keep Source",
            || inject("Right"),
            || inject("Left"),
        )
    } else {
        0
    };
    inject("Return");
    until("Keep Source dismissed confirmation", || {
        !confirm.is_mapped()
    });
    assert!(
        fixture
            .ids
            .iter()
            .all(|id| fixture.storage.get_source(id).is_ok()),
        "SOURCE_MANAGER_PAINTED_FOCUS cancelled nested confirmation must never delete any source"
    );
    eprintln!("NATIVE_FOCUS_SOURCE_MANAGER_PAINTED_FOCUS_PAINTED viewport={width}x{height} upper={upper_px} lower={lower_px} nested={confirm_px}");
    if negative {
        assert_eq!(
            upper_px, 0,
            "NATIVE_FOCUS_SOURCE_MANAGER_PAINTED_FOCUS_EXPECTED_NEGATIVE_PAINT: real upper action focus must have pixels"
        );
        unreachable!("NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS false pixel oracle was accepted");
    }
    let measured = match target {
        "upper" => upper_px,
        "lower" => lower_px,
        "confirm" => confirm_px,
        _ => panic!("unexpected SOURCE_MANAGER_PAINTED_FOCUS painted target"),
    };
    assert!(
        measured >= 15,
        "SOURCE_MANAGER_PAINTED_FOCUS selected actual native action focus was not visibly painted"
    );
    manager.close();
    win.destroy();
}

// Keep each rendered suppression/restore test in a fresh process. Repeated
// display-global GTK CSS provider churn across three widgets can itself
// leave a stale composited frame; the native physical graph remains complete
// in every test, while each individual button has a real positive/negative
// and restored pixel oracle on its own isolated X11 process.
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 source upper focus pixels compact"]
fn native_manager_paint_upper_640_480() {
    native_painted_manager(640, 480, "upper", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 source upper focus pixels TV"]
fn native_manager_paint_upper_1280_800() {
    native_painted_manager(1280, 800, "upper", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 source lower focus pixels compact"]
fn native_manager_paint_lower_640_480() {
    native_painted_manager(640, 480, "lower", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 source lower focus pixels TV"]
fn native_manager_paint_lower_1280_800() {
    native_painted_manager(1280, 800, "lower", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 nested source confirmation focus pixels compact"]
fn native_manager_paint_confirm_640_480() {
    native_painted_manager(640, 480, "confirm", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS X11 nested source confirmation focus pixels TV"]
fn native_manager_paint_confirm_1280_800() {
    native_painted_manager(1280, 800, "confirm", false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_MANAGER_PAINTED_FOCUS intentionally false source-manager pixel oracle"]
fn native_manager_paint_negative() {
    native_painted_manager(640, 480, "upper", true);
}

// NATIVE_FOCUS SOURCE_OFFLINE_REFRESH/SOURCE_REFRESH_PERSISTENCE/SOURCE_REFRESH_MODAL/SOURCE_REFRESH_CANCEL: complete offline source refresh and major
// reduction Keep Existing. Synthetic local M3U bytes are stored in a
// disposable private directory: this must never issue external network I/O.
fn native_source_refresh_paths(width: i32, height: i32, count: usize, negative: bool) {
    let (fixture, win, _view, manager, list) = source_fixture_window(count, width, height);
    let index = if count == 3 { 1 } else { 0 };
    let id = fixture.ids[index].clone();
    let path = fixture.dir.join(format!("playlist-{index}.m3u"));
    let make_playlist = |n: usize| {
        let mut body = "#EXTM3U\n".to_owned();
        for i in 0..n {
            body.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"fixture-{i}\",Fixture {i}\nhttps://example.invalid/stream/{i}\n"
            ));
        }
        body
    };
    fs::write(&path, make_playlist(20)).expect("synthetic local playlist");
    let origin = gio::File::for_path(&path).uri();
    fixture
        .storage
        .connect()
        .unwrap()
        .execute(
            "UPDATE iptv_sources SET origin_locator=?1 WHERE id=?2",
            rusqlite::params![origin.as_str(), &id],
        )
        .expect("source origin is a real local GFile URI");
    let refresh = controls(&list, index as i32).unwrap().buttons[0].clone();
    assert!(refresh.grab_focus());
    inject("Return");
    until(
        "native source refresh imported twenty local channels",
        || {
            fixture
                .storage
                .query_channels(&crate::streams::model::ChannelQuery::default())
                .is_ok_and(|p| p.total == 20)
        },
    );
    until("native successful Refresh returned to same source", || {
        controls(&list, index as i32).is_some_and(|r| r.buttons[0].has_focus())
    });
    assert_eq!(
        fixture.storage.get_source(&id).unwrap().name,
        format!("Fixture {index}")
    );
    if count == 3 {
        assert!(fixture.ids.iter().enumerate().all(|(i, other)| i == index
            || fixture
                .storage
                .get_source(other)
                .unwrap()
                .last_success_at
                .is_none()));
    }
    if negative {
        assert_eq!(
            fixture.storage.query_channels(&crate::streams::model::ChannelQuery::default()).unwrap().total,
            0,
            "NATIVE_FOCUS_SOURCE_REFRESH_PERSISTENCE_EXPECTED_NEGATIVE_ORACLE: successful native Refresh must actually persist twenty channels"
        );
        unreachable!("NATIVE_FOCUS SOURCE_REFRESH_PERSISTENCE intentionally wrong source-refresh oracle escaped");
    }

    // Replace the same source file with an 95%-smaller catalogue. A second
    // physical Refresh must request actual consent, not discard cached rows.
    fs::write(&path, make_playlist(1)).expect("major reduction local fixture");
    let refresh = controls(&list, index as i32).unwrap().buttons[0].clone();
    assert!(refresh.grab_focus());
    inject("Return");
    until("real major-reduction confirmation", || {
        source_sheet(&win, "Confirm Major Channel Reduction").is_some()
    });
    let confirm = source_sheet(&win, "Confirm Major Channel Reduction").unwrap();
    assert_eq!(
        fixture
            .storage
            .query_channels(&crate::streams::model::ChannelQuery::default())
            .unwrap()
            .total,
        20,
        "preview never removes previously cached channels"
    );
    press_sheet(&confirm, "Keep Existing");
    until(
        "Keep Existing dismissed without deleting cached channels",
        || !confirm.is_mapped(),
    );
    assert_eq!(
        fixture
            .storage
            .query_channels(&crate::streams::model::ChannelQuery::default())
            .unwrap()
            .total,
        20,
        "Keep Existing protects previous catalogue"
    );
    assert!(fixture.storage.get_source(&id).is_ok());
    assert!(
        manager.is_mapped(),
        "Keep Existing returns to source manager"
    );
    until("manager refocus after declined major reduction", || {
        controls(&list, index as i32).is_some_and(|r| r.buttons[0].has_focus())
    });

    // An invalid local document fails without network and preserves the 20
    // valid cached channels. Refreshed action remains reachable on retry.
    fs::write(&path, "not a valid M3U file\n").expect("malformed local fixture");
    assert!(controls(&list, index as i32).unwrap().buttons[0].grab_focus());
    inject("Return");
    until("malformed local source fails", || {
        fixture
            .storage
            .get_source(&id)
            .is_ok_and(|s| s.last_error_code.is_some())
    });
    assert_eq!(
        fixture
            .storage
            .query_channels(&crate::streams::model::ChannelQuery::default())
            .unwrap()
            .total,
        20
    );
    until("failed refresh leaves same row Retry available", || {
        controls(&list, index as i32)
            .is_some_and(|r| r.buttons[0].is_mapped() && r.buttons[0].is_sensitive())
    });
    // Retry a corrected file through the same real native button. A failure
    // must not leave the manager permanently disabled or retain stale error
    // status once the repaired source has been imported.
    fs::write(&path, make_playlist(21)).expect("corrected local M3U retry fixture");
    assert!(controls(&list, index as i32).unwrap().buttons[0].grab_focus());
    inject("Return");
    until(
        "successful retry replaced cached catalogue with 21 channels",
        || {
            fixture.storage.get_source(&id).is_ok_and(|source| {
                source.last_error_code.is_none()
                    && fixture
                        .storage
                        .query_channels(&crate::streams::model::ChannelQuery::default())
                        .is_ok_and(|channels| channels.total == 21)
            })
        },
    );
    until(
        "successful retry restored original source Refresh owner",
        || controls(&list, index as i32).is_some_and(|r| r.buttons[0].has_focus()),
    );
    manager.close();
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS offline one-source refresh success/failure and major-reduction Keep Existing compact"]
fn native_source_refresh_one_640_480() {
    native_source_refresh_paths(640, 480, 1, false);
}
#[test]
#[ignore = "NATIVE_FOCUS offline three-source refresh success/failure and major-reduction Keep Existing TV"]
fn native_source_refresh_three_1280_800() {
    native_source_refresh_paths(1280, 800, 3, false);
}
#[test]
#[ignore = "NATIVE_FOCUS deliberately wrong real SQLite source-refresh result"]
fn native_source_refresh_negative() {
    native_source_refresh_paths(640, 480, 1, true);
}

// NATIVE_FOCUS SOURCE_FILE_CHOOSER: use the production GtkFileDialog, its real mapped native X11
// chooser and XTest keyboard input. This tests permission-scoped local file
// selection, not a constructed GFile returned directly to the service.
fn native_source_file_chooser(width: i32, height: i32, negative: bool) {
    const PHYSICAL_CHOOSER: &str = r#"
import ctypes as c,sys,time
x=c.CDLL('libX11.so.6');t=c.CDLL('libXtst.so.6')
x.XOpenDisplay.argtypes=[c.c_char_p];x.XOpenDisplay.restype=c.c_void_p
d=x.XOpenDisplay(None);assert d
x.XDefaultRootWindow.argtypes=[c.c_void_p];x.XDefaultRootWindow.restype=c.c_ulong
x.XQueryTree.argtypes=[c.c_void_p,c.c_ulong,c.POINTER(c.c_ulong),c.POINTER(c.c_ulong),c.POINTER(c.POINTER(c.c_ulong)),c.POINTER(c.c_uint)]
x.XQueryTree.restype=c.c_int
x.XSetInputFocus.argtypes=[c.c_void_p,c.c_ulong,c.c_int,c.c_ulong]
x.XStringToKeysym.argtypes=[c.c_char_p];x.XStringToKeysym.restype=c.c_ulong
x.XKeysymToKeycode.argtypes=[c.c_void_p,c.c_ulong];x.XKeysymToKeycode.restype=c.c_uint
t.XTestFakeKeyEvent.argtypes=[c.c_void_p,c.c_uint,c.c_int,c.c_ulong]
x.XFlush.argtypes=[c.c_void_p]
def key(name,down=True):
 code=x.XKeysymToKeycode(d,x.XStringToKeysym(name.encode()));assert code,name
 assert t.XTestFakeKeyEvent(d,code,1 if down else 0,0)
def press(name):key(name);key(name,False)
time.sleep(1.0)
root=x.XDefaultRootWindow(d);a,b,n=c.c_ulong(),c.c_ulong(),c.c_uint();children=c.POINTER(c.c_ulong)()
assert x.XQueryTree(d,root,c.byref(a),c.byref(b),c.byref(children),c.byref(n)) and n.value
import subprocess,shutil
has_wm = shutil.which('xprop') is not None and 'window id #' in subprocess.run(
 ['xprop','-root','_NET_SUPPORTING_WM_CHECK'],capture_output=True,text=True).stdout
if not has_wm: x.XSetInputFocus(d,children[n.value-1],1,0)
x.XFlush(d)
key('Control_L');press('l');key('Control_L',False)
x.XFlush(d);time.sleep(.25)
for char in sys.argv[1]:
 press({'/':'slash','.':'period','-':'minus','_':'underscore'}.get(char,char))
x.XFlush(d);time.sleep(.15)
press('Return');x.XFlush(d);time.sleep(.6)
press('Return');x.XFlush(d)
print('NATIVE_FOCUS_SOURCE_FILE_CHOOSER_ACTUAL_XTEST_FILE_CHOOSER_TYPED',flush=True)
"#;
    let (fixture, win, _view, manager, list) = source_fixture_window(3, width, height);
    let id = fixture.ids[2].clone();
    let sibling = fixture.ids[0].clone();
    let old = fixture.storage.get_source(&id).unwrap().origin.locator;
    let selected_path = fixture.dir.join("replacement-safe.m3u");
    fs::write(
        &selected_path,
        "#EXTM3U\n#EXTINF:-1 tvg-id=\"selected-one\",Selected One\nhttps://example.invalid/stream-one\n#EXTINF:-1 tvg-id=\"selected-two\",Selected Two\nhttps://example.invalid/stream-two\n",
    )
    .expect("genuine local playlist file for GTK chooser");
    let replace = source_action(&win, &list, 2, 3, "Replace Playlist");
    press_sheet(&replace, "Reselect Local File");
    let mut driver = std::process::Command::new("python3")
        .args(["-c", PHYSICAL_CHOOSER, selected_path.to_str().unwrap()])
        .spawn()
        .expect("native XTest file chooser driver");
    until(
        "real GTK FileDialog physical selection and SQLite replacement",
        || {
            let _ = driver.try_wait();
            fixture.storage.get_source(&id).is_ok_and(|src| {
                src.origin.kind == OriginKind::LocalFile
                    && src.origin.locator.contains("replacement-safe.m3u")
            })
        },
    );
    assert!(
        driver.wait().unwrap().success(),
        "physical XTest driver completed"
    );
    assert_ne!(fixture.storage.get_source(&id).unwrap().origin.locator, old);
    assert!(fixture.storage.get_source(&sibling).is_ok());
    if negative {
        assert_eq!(
            fixture.storage.get_source(&sibling).unwrap().origin.locator,
            fixture.storage.get_source(&id).unwrap().origin.locator,
            "NATIVE_FOCUS_SOURCE_FILE_CHOOSER_EXPECTED_NEGATIVE_ORACLE: a real file chooser must not replace another source"
        );
        unreachable!("false selected-source oracle passed");
    }
    until("native chooser restored manager action focus", || {
        controls(&list, 2).is_some_and(|r| {
            r.buttons[3].has_focus()
                || r.row.has_focus()
                || gtk::prelude::GtkWindowExt::focus(&win).is_some_and(|owner| {
                    owner.is_mapped()
                        && (owner == r.row.clone().upcast::<gtk::Widget>()
                            || r.row.is_ancestor(&owner))
                })
        })
    });
    assert!(manager.is_mapped(), "chooser did not escape source manager");
    manager.close();
    win.destroy();
}

#[test]
#[ignore = "NATIVE_FOCUS SOURCE_FILE_CHOOSER genuine GTK file chooser compact, XTest local M3U selection"]
fn native_source_file_chooser_640_480() {
    native_source_file_chooser(640, 480, false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_FILE_CHOOSER genuine GTK file chooser TV, XTest local M3U selection"]
fn native_source_file_chooser_1280_800() {
    native_source_file_chooser(1280, 800, false);
}
#[test]
#[ignore = "NATIVE_FOCUS SOURCE_FILE_CHOOSER intentionally wrong selected-source UUID oracle"]
fn native_source_file_chooser_negative() {
    native_source_file_chooser(640, 480, true);
}

#[test]
fn guide_manager_batch_uses_one_validated_snapshot_for_many_playlists() {
    let fixture = Fixture::new(48);
    let conn = fixture.storage.connect().unwrap();
    // A nonempty catalogue exposes quadratic allocations from Vec::clone:
    // all 48 summaries must share one allocation, even with 64 guides.
    for i in 0..64 {
        conn.execute(
            "INSERT INTO epg_sources
             (id,name,origin_kind,origin_locator,enabled,created_at,updated_at,last_success_at)
             VALUES (?1,?2,'local_file','/synthetic/guide',1,1,1,1000)",
            params![format!("guide-{i}"), format!("Synthetic Guide {i}")],
        )
        .unwrap();
    }
    let values = super::read_playlist_guide_details_batch(&conn, &fixture.ids).unwrap();
    assert_eq!(values.len(), fixture.ids.len());
    let first = &values[0].as_ref().unwrap().options;
    assert_eq!(first.len(), 64);
    for value in &values {
        let value = value.as_ref().unwrap();
        assert!(std::sync::Arc::ptr_eq(first, &value.options));
        assert_eq!(
            value.choice,
            crate::epg::bindings::PlaylistGuideChoice::Inherit
        );
        assert_eq!((value.total, value.matched), (0, 0));
    }
    assert!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap()
            == "ok"
    );
}

#[test]
fn guide_manager_coverage_respects_optout_manual_target_and_other_playlist() {
    use crate::epg::bindings::{
        set_playlist_guide_choice, set_row_mapping, set_shared_guide, ConfirmedGuideSelection,
        ConfirmedRowMapping, PlaylistGuideChoice,
    };
    let fixture = Fixture::new(2);
    let mut conn = fixture.storage.connect().unwrap();
    let first = &fixture.ids[0];
    let second = &fixture.ids[1];
    conn.execute(
        "INSERT INTO epg_sources(id,name,origin_kind,origin_locator,enabled,created_at,updated_at,last_success_at)
         VALUES ('guide','Synthetic','local_file','/fabricated/guide',1,1,1,1000)",
        [],
    )
    .unwrap();
    for target in ["exact", "manual"] {
        conn.execute(
            "INSERT INTO epg_channels(source_id,channel_id,display_name)
             VALUES('guide',?1,'Synthetic')",
            [target],
        )
        .unwrap();
    }
    for (row, playlist) in [("first-row", first), ("second-row", second)] {
        conn.execute(
            "INSERT INTO iptv_channels(
                id,source_id,playlist_order,imported_name,stream_url,tvg_id,created_at,updated_at)
             VALUES (?1,?2,0,'Synthetic','https://invalid.example/stream','exact',1,1)",
            params![row, playlist],
        )
        .unwrap();
    }
    set_shared_guide(
        &mut conn,
        ConfirmedGuideSelection::after_user_confirmation(),
        Some("guide"),
    )
    .unwrap();
    set_playlist_guide_choice(
        &mut conn,
        ConfirmedGuideSelection::after_user_confirmation(),
        first,
        PlaylistGuideChoice::NoGuide,
        1001,
    )
    .unwrap();
    set_row_mapping(
        &mut conn,
        ConfirmedRowMapping::after_user_confirmation_for_this_stream(),
        "first-row",
        "guide",
        "manual",
        1002,
    )
    .unwrap();
    let counts = super::read_playlist_guide_details_batch(&conn, &fixture.ids).unwrap();
    assert_eq!(
        (
            counts[0].as_ref().unwrap().total,
            counts[0].as_ref().unwrap().matched
        ),
        (1, 1)
    );
    assert_eq!(
        (
            counts[1].as_ref().unwrap().total,
            counts[1].as_ref().unwrap().matched
        ),
        (1, 1)
    );
    assert_eq!(
        counts[0].as_ref().unwrap().choice,
        PlaylistGuideChoice::NoGuide
    );
    assert_eq!(
        counts[1].as_ref().unwrap().choice,
        PlaylistGuideChoice::Inherit
    );
    conn.execute("UPDATE epg_sources SET enabled=0 WHERE id='guide'", [])
        .unwrap();
    let disabled = super::read_playlist_guide_details_batch(&conn, &fixture.ids).unwrap();
    assert_eq!(disabled[0].as_ref().unwrap().matched, 0);
    assert_eq!(disabled[1].as_ref().unwrap().matched, 0);
    conn.execute("DELETE FROM epg_sources WHERE id='guide'", [])
        .unwrap();
    let deleted = super::read_playlist_guide_details_batch(&conn, &fixture.ids).unwrap();
    assert_eq!(
        deleted[0].as_ref().unwrap().choice,
        PlaylistGuideChoice::NoGuide
    );
    assert_eq!(
        deleted[1].as_ref().unwrap().choice,
        PlaylistGuideChoice::Inherit
    );
    assert_eq!(deleted[0].as_ref().unwrap().matched, 0);
    assert_eq!(deleted[1].as_ref().unwrap().matched, 0);
}

/// Opens the copies from the manager with a remote, keeps one and deletes one.
fn native_recovery_copies(width: i32, height: i32) {
    adw::init().expect("native display");
    let resource =
        gio::Resource::from_data(&glib::Bytes::from_static(crate::GRESOURCE_BYTES)).unwrap();
    gio::resources_register(&resource);
    let fixture = Fixture::new(1);
    let copy = |prefix: &str, seconds: u64| {
        let path = fixture
            .dir
            .join(format!("{prefix}{}.sqlite3", uuid::Uuid::new_v4()));
        let file = fs::File::create(&path).unwrap();
        file.set_len(1_500_000).unwrap();
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
        path
    };
    let newest = copy("broadcaster-damaged-", 1_800_000_000);
    let oldest = copy(".broadcaster-d1-recovery-", 1_700_000_000);
    let service = glib::MainContext::default()
        .block_on(StreamsService::with_storage(fixture.storage.clone()))
        .expect("real SQLite service");
    let app = TvApplication::new();
    app.register(None::<&gio::Cancellable>)
        .expect("application register");
    let win = crate::window::TvWindow::new(&app);
    win.set_default_size(width, height);
    win.present();
    spin();
    descendants(win.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<adw::ViewStack>().ok())
        .expect("real window page stack")
        .set_visible_child_name("streams");
    spin();
    let view = find_view(win.upcast_ref()).expect("real My Channels view");
    view.source_manager_install_test_service(service);

    let sheet_named = |title: &str| {
        descendants(win.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<adw::Dialog>().ok())
            .find(|dialog| dialog.is_mapped() && dialog.title() == title)
    };
    let buttons = |dialog: &adw::Dialog, label: &str| -> Vec<gtk::Button> {
        descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|button| button.label().is_some_and(|text| text == label))
            .collect()
    };
    let list_with = |count: usize| {
        until("recovery copies listed", || {
            sheet_named("Recovery Copies")
                .is_some_and(|dialog| buttons(&dialog, "Delete").len() == count)
        });
        sheet_named("Recovery Copies").unwrap()
    };

    let (manager, _) = open(&view, &win, 1);
    assert!(buttons(&manager, "Backup / Restore")[0].grab_focus());
    inject("Return");
    until("database actions", || {
        sheet_named("Database Backup and Restore").is_some()
    });
    let actions = sheet_named("Database Backup and Restore").unwrap();
    assert!(buttons(&actions, "Import and Replace Database")[0].grab_focus());
    inject("Down");
    assert!(buttons(&actions, "Manage Recovery Copies")[0].has_focus());
    inject("Return");

    // Declining keeps the file and returns to the list.
    let list = list_with(2);
    let delete = buttons(&list, "Delete");
    assert!(delete[0].grab_focus());
    inject("Down");
    assert!(delete[1].has_focus(), "Down reaches the next copy");
    inject("Down");
    assert!(
        buttons(&list, "Close")[0].has_focus(),
        "Down leaves the list"
    );
    inject("Up");
    inject("Up");
    assert!(delete[0].has_focus(), "Up returns to the first copy");
    inject("Return");
    until("confirmation", || {
        sheet_named("Delete Recovery Copy?").is_some()
    });
    let confirmation = sheet_named("Delete Recovery Copy?").unwrap();
    assert!(
        buttons(&confirmation, "Keep Copy")[0].has_focus(),
        "the harmless choice is focused first"
    );
    inject("Return");
    let list = list_with(2);
    assert!(newest.exists() && oldest.exists());

    assert!(buttons(&list, "Delete")[0].grab_focus());
    inject("Return");
    until("second confirmation", || {
        sheet_named("Delete Recovery Copy?").is_some()
    });
    inject("Right");
    inject("Return");
    let list = list_with(1);
    assert!(!newest.exists(), "the newest copy is listed first");
    assert!(oldest.exists(), "only the selected copy is deleted");

    inject("XF86Back");
    until("Back closes the list", || !list.is_mapped());
    assert!(manager.is_mapped(), "the manager stays open");
    win.destroy();
}

#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_recovery_copies_640_480() {
    native_recovery_copies(640, 480);
}
#[test]
#[ignore = "real GTK/XTest and SQLite service"]
fn native_recovery_copies_1280_800() {
    native_recovery_copies(1280, 800);
}
