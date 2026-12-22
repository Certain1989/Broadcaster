// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Playable My Channels vertical slice. Network/SQLite calls are exclusively
//! through the asynchronous service; stale generations cannot mutate GTK.
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    time::Duration,
};

use adw::{glib, gtk, prelude::*, subclass::prelude::*};
use gettextrs::gettext;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::epg_projection::{
    next_projection_deadline, DeliveryKey, ProjectionOutcome, ProjectionService,
};
use crate::epg::{
    bindings::SemanticProgrammeState,
    cache::{Coverage, Freshness},
    model::Certainty,
};

use crate::{
    application::{StreamHeaders, TvApplication, VideoInfo},
    utils::spawn,
};

use super::{
    model::{
        ChannelId, ChannelPage, ChannelQuery, FacetSelection, FacetValue, FilterDimension,
        FilterOptions, SortOrder, Source,
    },
    rows::{StreamRows, StreamSlot, PAGE_SIZE},
    service::StreamsService,
};

// These time labels are for presentation only; guide matching remains in UTC.
// Injecting the zone makes fall-back/repeated-hour cases testable without
// mutating the process-wide TZ or relying on a CI runner's local timezone.
#[derive(Clone)]
struct ProgrammeLocalClock {
    clock: String,
    date: String,
    offset: String,
}

fn programme_clock_at(at: i64, zone: &glib::TimeZone) -> Option<ProgrammeLocalClock> {
    let local = glib::DateTime::from_unix_utc(at)
        .ok()?
        .to_timezone(zone)
        .ok()?;
    Some(ProgrammeLocalClock {
        clock: local.format(&gettext("%H:%M")).ok()?.to_string(),
        date: local.format("%Y-%m-%d").ok()?.to_string(),
        offset: local.format("%z").ok()?.to_string(),
    })
}

/// Add both offsets when an interval traverses an offset change; add dates
/// when local calendar days differ. Stable same-day ranges stay compact.
pub(super) fn programme_range_in_timezone(
    start_utc: i64,
    stop_utc: i64,
    zone: &glib::TimeZone,
) -> String {
    let (Some(start), Some(stop)) = (
        programme_clock_at(start_utc, zone),
        programme_clock_at(stop_utc, zone),
    ) else {
        return gettext("Unknown time");
    };
    let dates_differ = start.date != stop.date;
    let offsets_differ = start.offset != stop.offset;
    let label = |point: &ProgrammeLocalClock| {
        let mut parts = Vec::new();
        if dates_differ {
            parts.push(point.date.as_str());
        }
        parts.push(point.clock.as_str());
        if offsets_differ {
            parts.push(point.offset.as_str());
        }
        parts.join(" ")
    };
    format!("{} – {}", label(&start), label(&stop))
}

/// A repeated local clock time must not be mistaken for its other UTC instant.
/// The neighbouring UTC hour check covers both sides of Berlin's repeated
/// autumn hour; it does not reinterpret, round, or infer programme duration.
fn repeated_local_hour(at: i64, point: &ProgrammeLocalClock, zone: &glib::TimeZone) -> bool {
    [-3600_i64, 3600].into_iter().any(|difference| {
        at.checked_add(difference)
            .and_then(|other| programme_clock_at(other, zone))
            .is_some_and(|other| {
                other.date == point.date
                    && other.clock == point.clock
                    && other.offset != point.offset
            })
    })
}

pub(super) fn programme_next_in_timezone(
    next_utc: i64,
    reference_utc: i64,
    zone: &glib::TimeZone,
) -> String {
    let Some(point) = programme_clock_at(next_utc, zone) else {
        return gettext("Unknown time");
    };
    let mut parts = Vec::new();
    if programme_clock_at(reference_utc, zone).is_some_and(|reference| reference.date != point.date)
    {
        parts.push(point.date.clone());
    }
    parts.push(point.clock.clone());
    if repeated_local_hour(next_utc, &point, zone) {
        parts.push(point.offset);
    }
    parts.join(" ")
}

/// Construct the *final* visible status. In particular, a valid Now time
/// range must never discard Aging, partial coverage or refresh-failure state.
pub(super) fn compose_epg_status(
    freshness: Freshness,
    coverage: &Coverage,
    truncated: bool,
    current_range: Option<&str>,
    current_ambiguous: bool,
    refresh_failed: bool,
) -> String {
    let qualifier = if truncated {
        gettext("Guide window incomplete")
    } else if matches!(coverage, Coverage::Disabled) {
        gettext("Selected programme guide disabled")
    } else {
        match freshness {
            Freshness::NeverFetched => gettext("Guide not fetched yet"),
            Freshness::Stale => gettext("Guide stale; current programme unknown"),
            Freshness::Unknown => gettext("Guide freshness unknown"),
            Freshness::Aging => gettext("Guide cache aging; coverage unverified"),
            Freshness::Fresh => match coverage {
                Coverage::Partial { .. } => gettext("Guide coverage is partial"),
                Coverage::NoData => gettext("Guide has no programme data"),
                Coverage::Disabled => unreachable!("disabled coverage handled above"),
            },
        }
    };

    let mut parts = Vec::new();
    let may_show_current = !truncated
        && matches!(freshness, Freshness::Fresh | Freshness::Aging)
        && matches!(coverage, Coverage::Partial { .. });
    if may_show_current {
        if current_ambiguous {
            parts.push(gettext("Overlapping programme entries; now unknown"));
        } else if let Some(range) = current_range {
            parts.push(range.to_owned());
        }
    }
    parts.push(qualifier);
    if refresh_failed {
        parts.push(gettext("Last refresh failed; cached guide"));
    }
    parts.join(" · ")
}

#[derive(Clone)]
struct RowUi {
    title: gtk::Label,
    icon: gtk::Image,
    logo: gtk::Picture,
    summary: gtk::Label,
    details: gtk::Label,
    epg_title: gtk::Label,
    epg_next: gtk::Label,
    epg_progress: gtk::ProgressBar,
    epg_status: gtk::Label,
    reveal: gtk::Revealer,
    play: gtk::Button,
    edit: gtk::Button,
    mapping: gtk::Button,
    star: gtk::Button,
}

struct BoundRow {
    ui: RowUi,
    connection: Option<(StreamSlot, glib::SignalHandlerId)>,
    request: Option<(DeliveryKey, Arc<AtomicBool>)>,
    next_update_at: Option<i64>,
}

// Visible textures have a small pixel-budgeted LRU. Only the currently bound
// GTK rows initiate downloads; no 10k-logo preload is possible.
#[derive(Default)]
struct LogoState {
    textures: HashMap<String, gtk::gdk::Texture>,
    lru: std::collections::VecDeque<String>,
    pending: HashSet<String>,
    // Bound rows that found every download slot taken, with their logo. A row is
    // in here at most once and leaves when it is unbound.
    waiting: std::collections::VecDeque<(usize, String)>,
    // Avoid repeatedly downloading invalid/offline images during row recycling.
    failed: HashMap<String, std::time::Instant>,
    pixels: u64,
}

impl LogoState {
    const MAX_PENDING: usize = 16;

    /// Whether the caller must load this logo now. Without a free slot it waits
    /// for `next_waiting`, because a bound row does not ask a second time.
    fn admit(&mut self, row: usize, url: &str) -> bool {
        self.unbind(row);
        if self.textures.contains_key(url)
            || self.pending.contains(url)
            || self
                .failed
                .get(url)
                .is_some_and(|last| last.elapsed() < Duration::from_secs(90))
        {
            return false;
        }
        if self.pending.len() >= Self::MAX_PENDING {
            self.waiting.push_back((row, url.to_owned()));
            return false;
        }
        self.failed.remove(url);
        self.pending.insert(url.to_owned());
        true
    }

    /// A recycled row no longer needs its logo. Without this, scrolling during
    /// slow downloads would let the queue grow with every page.
    fn unbind(&mut self, row: usize) {
        self.waiting.retain(|(waiting, _)| *waiting != row);
    }

    /// The next logo to load after another one has finished. `bound` holds the
    /// logos of the current rows and whether their row is on the screen. Every
    /// logo leaves the queue once, so completed downloads cannot cascade.
    fn next_waiting(&mut self, bound: &HashMap<String, bool>) -> Option<String> {
        self.waiting.retain(|(_, url)| bound.contains_key(url));
        while !self.waiting.is_empty() && self.pending.len() < Self::MAX_PENDING {
            let index = self
                .waiting
                .iter()
                .position(|(_, url)| bound[url])
                .unwrap_or_default();
            let (row, url) = self.waiting.remove(index)?;
            if self.admit(row, &url) {
                return Some(url);
            }
        }
        None
    }

    fn insert(&mut self, url: String, texture: gtk::gdk::Texture) {
        if let Some(old) = self.textures.remove(&url) {
            self.pixels = self
                .pixels
                .saturating_sub(old.width() as u64 * old.height() as u64);
        }
        self.lru.retain(|key| key != &url);
        self.pixels += texture.width() as u64 * texture.height() as u64;
        self.textures.insert(url.clone(), texture);
        self.lru.push_back(url);
        while self.textures.len() > 64 || self.pixels > 4_194_304 {
            if let Some(key) = self.lru.pop_front() {
                if let Some(old) = self.textures.remove(&key) {
                    self.pixels = self
                        .pixels
                        .saturating_sub(old.width() as u64 * old.height() as u64);
                }
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod logo_queue_tests {
    use super::*;

    #[test]
    fn every_bound_logo_is_loaded_once_and_visible_rows_go_first() {
        let url = |i: usize| format!("https://example.invalid/{i}.png");
        let mut state = LogoState::default();
        let mut loading: Vec<String> = (0..100)
            .filter(|&row| state.admit(row, &url(row)))
            .map(url)
            .collect();
        assert_eq!(loading.len(), LogoState::MAX_PENDING);
        // Asking again while waiting does not queue a second download.
        assert!(!state.admit(99, &url(99)));
        assert_eq!(state.waiting.len(), 100 - LogoState::MAX_PENDING);

        // Rows 0 to 9 were recycled, rows 80 to 89 are on the screen.
        let bound: HashMap<_, _> = (10..100).map(|i| (url(i), (80..90).contains(&i))).collect();
        let mut order = Vec::new();
        while let Some(done) = loading.pop() {
            state.pending.remove(&done);
            state.failed.insert(done, std::time::Instant::now());
            if let Some(next) = state.next_waiting(&bound) {
                order.push(next.clone());
                loading.push(next);
            }
            assert!(state.pending.len() <= LogoState::MAX_PENDING);
        }
        let expected: Vec<_> = (80..90).chain(16..80).chain(90..100).map(url).collect();
        assert_eq!(order, expected);
        assert!(state.waiting.is_empty() && state.pending.is_empty());
    }

    #[test]
    fn logos_of_recycled_rows_leave_the_queue_while_downloads_hang() {
        let url = |i: usize| format!("https://example.invalid/{i}.png");
        let mut state = LogoState::default();
        // GTK shows 10,000 channels with 20 row widgets.
        for channel in 0..10_000 {
            let row = channel % 20;
            state.unbind(row);
            state.admit(row, &url(channel));
            assert!(state.waiting.len() <= 20);
        }
        assert_eq!(state.pending.len(), LogoState::MAX_PENDING);
        let waiting: Vec<_> = state.waiting.iter().map(|(_, url)| url.clone()).collect();
        assert_eq!(waiting, (9_980..10_000).map(url).collect::<Vec<_>>());
        // Rows that leave without a new channel do not stay behind.
        for row in 0..20 {
            state.unbind(row);
        }
        assert!(state.waiting.is_empty());
        // Two rows with the same logo wait for one download.
        state.admit(1, &url(10_000));
        state.admit(2, &url(10_000));
        state.pending.clear();
        let bound = HashMap::from([(url(10_000), true)]);
        assert_eq!(state.next_waiting(&bound), Some(url(10_000)));
        assert_eq!(state.next_waiting(&bound), None);
    }
}

struct InstalledFacets {
    sources: Vec<Source>,
    source_options: FilterOptions,
    group_options: FilterOptions,
    language_options: FilterOptions,
    country_options: FilterOptions,
    region_options: FilterOptions,
}

mod imp {
    use super::*;

    #[derive(Default, gtk::CompositeTemplate)]
    #[template(file = "src/streams/view.blp")]
    pub struct TvStreamsView {
        #[template_child]
        pub(super) search_entry: TemplateChild<gtk::SearchEntry>,
        #[template_child]
        pub(super) keyboard_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) filter_bar: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) advanced_filter_bar: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) actions_bar: TemplateChild<gtk::Box>,
        #[template_child]
        pub(super) source_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) group_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) language_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) country_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) region_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) clear_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) favourites_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) show_all_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) manage_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) sort_filter: TemplateChild<gtk::DropDown>,
        #[template_child]
        pub(super) add_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) count_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub(super) results_stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub(super) results_list: TemplateChild<gtk::ListView>,
        #[template_child]
        pub(super) empty_page: TemplateChild<adw::StatusPage>,
        #[template_child]
        pub(super) restore_button: TemplateChild<gtk::Button>,

        pub(super) compact: Cell<bool>,
        pub(super) service: RefCell<Option<StreamsService>>,
        pub(super) opening: Cell<bool>,
        pub(super) rows: OnceCell<StreamRows>,
        pub(super) selection: OnceCell<gtk::SingleSelection>,
        pub(super) query: RefCell<ChannelQuery>,
        pub(super) starred_busy: RefCell<HashSet<ChannelId>>,
        pub(super) generation: Cell<u64>,
        pub(super) play_serial: Cell<u64>,
        pub(super) search_serial: Cell<u64>,
        pub(super) suppress_controls: Cell<bool>,
        pub(super) in_flight: RefCell<HashSet<u32>>,
        pub(super) source_values: RefCell<Vec<Option<String>>>,
        pub(super) group_values: RefCell<Vec<FacetSelection>>,
        pub(super) language_values: RefCell<Vec<FacetSelection>>,
        pub(super) country_values: RefCell<Vec<FacetSelection>>,
        pub(super) region_values: RefCell<Vec<FacetSelection>>,
        pub(super) selected_id: RefCell<Option<ChannelId>>,
        pub(super) expanded_id: RefCell<Option<ChannelId>>,
        pub(super) restore_results_focus: Cell<bool>,
        pub(super) pending_star_focus: RefCell<Option<ChannelId>>,
        pub(super) last_index: Cell<u32>,
        pub(super) bindings: RefCell<HashMap<usize, BoundRow>>,
        pub(super) projection: OnceCell<ProjectionService>,
        pub(super) projection_serial: Cell<u64>,
        pub(super) epg_generation: Cell<u64>,
        // Read by the production-only EPG timer, absent in test builds.
        #[cfg_attr(test, allow(dead_code))]
        pub(super) epg_ticks: Cell<u64>,
        #[cfg_attr(test, allow(dead_code))]
        pub(super) epg_poll_busy: Cell<bool>,
        pub(super) logos: RefCell<LogoState>,
        pub(super) manager_list: RefCell<Option<glib::WeakRef<gtk::ListBox>>>,
        pub(super) manager_add: RefCell<Option<glib::WeakRef<gtk::Button>>>,
        pub(super) manager_status: RefCell<Option<glib::WeakRef<gtk::Label>>>,
        pub(super) manager_generation: Cell<u64>,
        pub(super) manager_focus: RefCell<Option<(String, usize, i32)>>,
        pub(super) manager_rebuilding: Cell<bool>,
        #[cfg(test)]
        pub(super) fake_player_enabled: Cell<bool>,
        #[cfg(test)]
        pub(super) fake_player_calls: Cell<usize>,
        #[cfg(test)]
        pub(super) fake_edit_calls: Cell<usize>,
        #[cfg(test)]
        pub(super) fake_mapping_calls: Cell<usize>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TvStreamsView {
        const NAME: &'static str = "TvStreamsView";
        type Type = super::TvStreamsView;
        type ParentType = adw::Bin;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }
        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for TvStreamsView {
        fn properties() -> &'static [glib::ParamSpec] {
            use std::sync::OnceLock;
            static PROPS: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPS.get_or_init(|| vec![glib::ParamSpecBoolean::builder("compact").build()])
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "compact" => self.compact.get().to_value(),
                _ => unreachable!("unknown streams property"),
            }
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            match pspec.name() {
                "compact" => {
                    let compact = value.get::<bool>().expect("compact is a boolean");
                    self.compact.set(compact);
                    let orientation = if compact {
                        gtk::Orientation::Vertical
                    } else {
                        gtk::Orientation::Horizontal
                    };
                    self.filter_bar.set_orientation(orientation);
                    self.advanced_filter_bar.set_orientation(orientation);
                    self.actions_bar.set_orientation(orientation);
                }
                _ => unreachable!("unknown streams property"),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            self.obj().initialize();
        }
    }
    impl WidgetImpl for TvStreamsView {}
    impl BinImpl for TvStreamsView {}
}

glib::wrapper! {
    pub struct TvStreamsView(ObjectSubclass<imp::TvStreamsView>)
        @extends gtk::Widget, adw::Bin,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl TvStreamsView {
    fn initialize(&self) {
        let imp = self.imp();
        crate::keyboard::bind_launcher(
            &imp.keyboard_button,
            &imp.search_entry.get(),
            crate::keyboard::KeyboardOptions::default(),
        );
        imp.projection
            .set(ProjectionService::new())
            .expect("EPG projection initialized once");
        let rows = StreamRows::new();
        let selection = gtk::SingleSelection::new(Some(rows.clone()));
        selection.set_autoselect(true);
        selection.set_can_unselect(false);
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, item| view.setup_row(item)
        ));
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, item| view.bind_row(item)
        ));
        factory.connect_unbind(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, item| view.unbind_row(item)
        ));
        factory.connect_teardown(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, item| view.teardown_row(item)
        ));
        imp.results_list.set_factory(Some(&factory));
        imp.results_list.set_model(Some(&selection));
        imp.rows.set(rows).expect("rows only initialized once");
        imp.selection
            .set(selection.clone())
            .expect("selection only initialized once");

        imp.source_values.replace(vec![None]);
        imp.group_values.replace(vec![FacetSelection::Any]);
        imp.language_values.replace(vec![FacetSelection::Any]);
        imp.country_values.replace(vec![FacetSelection::Any]);
        imp.region_values.replace(vec![FacetSelection::Any]);
        self.update_dropdown(&imp.source_filter, &[gettext("All sources")], 0);
        self.update_dropdown(&imp.group_filter, &[gettext("All groups")], 0);
        self.update_dropdown(&imp.language_filter, &[gettext("All languages")], 0);
        self.update_dropdown(&imp.country_filter, &[gettext("All countries")], 0);
        self.update_dropdown(&imp.region_filter, &[gettext("All regions")], 0);
        self.update_dropdown(
            &imp.sort_filter,
            &[gettext("Playlist order"), gettext("Name"), gettext("Group")],
            0,
        );
        imp.source_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let selected = dropdown.selected() as usize;
                if let Some(source) = view.imp().source_values.borrow().get(selected).cloned() {
                    view.imp().query.borrow_mut().source_id = source;
                    view.reload();
                }
            }
        ));
        imp.group_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let selected = dropdown.selected() as usize;
                if let Some(group) = view.imp().group_values.borrow().get(selected).cloned() {
                    view.imp().query.borrow_mut().group = group;
                    view.reload();
                }
            }
        ));
        imp.language_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let index = dropdown.selected() as usize;
                if let Some(selected) = view.imp().language_values.borrow().get(index).cloned() {
                    view.imp().query.borrow_mut().language = selected;
                    view.reload();
                }
            }
        ));
        imp.country_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let index = dropdown.selected() as usize;
                if let Some(selected) = view.imp().country_values.borrow().get(index).cloned() {
                    view.imp().query.borrow_mut().country = selected;
                    view.reload();
                }
            }
        ));
        imp.region_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let index = dropdown.selected() as usize;
                if let Some(selected) = view.imp().region_values.borrow().get(index).cloned() {
                    view.imp().query.borrow_mut().region = selected;
                    view.reload();
                }
            }
        ));
        imp.sort_filter.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |dropdown| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                view.imp().query.borrow_mut().sort = match dropdown.selected() {
                    1 => SortOrder::Name,
                    2 => SortOrder::Group,
                    _ => SortOrder::PlaylistOrder,
                };
                view.reload();
            }
        ));
        imp.favourites_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| view.switch_favourites_mode()
        ));
        imp.show_all_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| view.switch_favourites_mode()
        ));
        imp.clear_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| {
                view.imp().suppress_controls.set(true);
                view.imp()
                    .search_serial
                    .set(view.imp().search_serial.get().wrapping_add(1));
                let favourites_only = view.imp().query.borrow().favourites_only;
                *view.imp().query.borrow_mut() = ChannelQuery {
                    favourites_only,
                    ..ChannelQuery::default()
                };
                view.imp().search_entry.set_text("");
                view.imp().suppress_controls.set(false);
                view.reload();
            }
        ));
        imp.search_entry.connect_search_changed(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let serial = view.imp().search_serial.get().wrapping_add(1);
                view.imp().search_serial.set(serial);
                glib::timeout_add_local_once(
                    Duration::from_millis(250),
                    glib::clone!(
                        #[weak]
                        view,
                        move || {
                            if view.imp().search_serial.get() != serial {
                                return;
                            }
                            let text = view.imp().search_entry.text().to_string();
                            let text: String = text.chars().take(256).collect();
                            view.imp().query.borrow_mut().search =
                                (!text.is_empty()).then_some(text);
                            view.reload();
                        }
                    ),
                );
            }
        ));
        selection.connect_selected_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |selection| {
                if view.imp().suppress_controls.get() {
                    return;
                }
                let index = selection.selected();
                if index == gtk::INVALID_LIST_POSITION {
                    return;
                }
                view.imp().last_index.set(index);
                if let Some(channel) = view.imp().rows.get().and_then(|r| r.channel(index)) {
                    view.imp().selected_id.replace(Some(channel.id));
                } else {
                    view.request_page(index);
                }
            }
        ));
        imp.results_list.connect_activate(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_, position| view.activate_position(position)
        ));
        imp.add_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| super::management::show_add_menu(&view)
        ));

        imp.manage_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| super::management::show_manager(&view)
        ));
        imp.results_stack.set_visible_child_name("loading");
        imp.restore_button.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            move |_| super::management::choose_database_import(&view)
        ));
        #[cfg(not(test))]
        self.open_service();
    }

    /// Open the channel database. A failure can be temporary, so Retry comes
    /// back here until the service exists.
    #[cfg_attr(test, allow(dead_code))]
    fn open_service(&self) {
        if self.imp().opening.replace(true) {
            return;
        }
        self.imp().results_stack.set_visible_child_name("loading");
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let opened = StreamsService::open().await;
                view.imp().opening.set(false);
                view.imp().restore_button.set_visible(opened.is_err());
                match opened {
                    Ok(service) => {
                        let remembered = service.favourites_only().await;
                        view.imp().service.replace(Some(service));
                        if let Ok(enabled) = remembered {
                            view.imp().query.borrow_mut().favourites_only = enabled;
                        }
                        view.update_favourites_mode_button();
                        view.reload();
                        // Initialize the optional EPG scheduler only after the
                        // shared SQLite catalogue has opened successfully.
                        // Unconfigured guides cause no network access.
                        let _ = crate::epg::desktop::ensure_started().await;
                        view.start_epg_clock();
                    }
                    Err(_) => view.imp().results_stack.set_visible_child_name("error"),
                }
            }
        ));
    }

    fn update_favourites_mode_button(&self) {
        let active = self.imp().query.borrow().favourites_only;
        self.imp()
            .favourites_button
            .set_label(if active { "★" } else { "☆" });
        let tooltip = if active {
            gettext("Show all channels")
        } else {
            gettext("Show favourites only")
        };
        self.imp()
            .favourites_button
            .set_tooltip_text(Some(&tooltip));
    }

    fn switch_favourites_mode(&self) {
        let Some(service) = self.imp().service.borrow().clone() else {
            return;
        };
        let enabled = !self.imp().query.borrow().favourites_only;
        self.imp().favourites_button.set_sensitive(false);
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let outcome = service.set_favourites_only(enabled).await;
                view.imp().favourites_button.set_sensitive(true);
                match outcome {
                    Ok(_) => {
                        view.imp().query.borrow_mut().favourites_only = enabled;
                        view.update_favourites_mode_button();
                        view.reload();
                    }
                    Err(_) => view.toast(&gettext("The favourites view could not be changed")),
                }
            }
        ));
    }

    fn restore_pending_star_focus(&self) {
        let Some(id) = self.imp().pending_star_focus.borrow().clone() else {
            return;
        };
        if self.imp().selected_id.borrow().as_deref() != Some(id.as_str()) {
            return;
        }
        let star = self.imp().bindings.borrow().values().find_map(|binding| {
            let (slot, _) = binding.connection.as_ref()?;
            (slot.channel().is_some_and(|row| row.id == id)
                && binding.ui.star.is_mapped()
                && binding.ui.star.is_sensitive())
            .then(|| binding.ui.star.clone())
        });
        if star.is_some_and(|button| button.grab_focus()) {
            self.imp().pending_star_focus.replace(None);
        }
    }

    fn toggle_row_star(&self, id: ChannelId) {
        let Some(service) = self.imp().service.borrow().clone() else {
            return;
        };
        if !self.imp().starred_busy.borrow_mut().insert(id.clone()) {
            return;
        }
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let result = service.toggle_favourite(&id).await;
                view.imp().starred_busy.borrow_mut().remove(&id);
                match result {
                    Ok(_) => {
                        view.imp().pending_star_focus.replace(Some(id));
                        view.reload();
                    }
                    Err(_) => view.toast(&gettext("The favourite could not be saved")),
                }
            }
        ));
    }

    /// Report a failed action. Storage errors carry no detail a user can act on.
    fn toast(&self, message: &str) {
        if let Some(window) = self.root().and_downcast::<crate::window::TvWindow>() {
            window.add_toast(adw::Toast::new(message));
        }
    }

    fn update_dropdown(&self, dropdown: &gtk::DropDown, labels: &[String], selected: u32) {
        let references: Vec<&str> = labels.iter().map(String::as_str).collect();
        let model = gtk::StringList::new(&references);
        // GtkDropDown's search is not automatically text-aware for a
        // StringList. Bind the visible StringObject.string property so typed
        // source/country/language fragments filter the *same* item identities
        // rather than merely opening an unfiltered SearchEntry.
        if dropdown.enables_search() {
            let label = gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                None::<&gtk::Expression>,
                "string",
            );
            dropdown.set_expression(Some(&label));
            dropdown.set_search_match_mode(gtk::StringFilterMatchMode::Substring);
        }
        dropdown.set_model(Some(&model));
        dropdown.set_selected(selected);
    }

    pub fn reload(&self) {
        let imp = self.imp();
        let Some(service) = imp.service.borrow().clone() else {
            // Tests install their own service.
            #[cfg(not(test))]
            self.open_service();
            return;
        };
        self.invalidate_epg();
        // A filter/source refresh may recycle the currently focused action.
        // Restore focus to the new list item, never to a detached button.
        imp.restore_results_focus
            .set(imp.bindings.borrow().values().any(|binding| {
                binding.ui.play.has_focus()
                    || binding.ui.edit.has_focus()
                    || binding.ui.mapping.has_focus()
                    || binding.ui.star.has_focus()
            }));
        let generation = imp.generation.get().wrapping_add(1);
        imp.generation.set(generation);
        imp.in_flight.borrow_mut().clear();
        imp.results_stack.set_visible_child_name("loading");
        let mut query = imp.query.borrow().clone();
        query.limit = PAGE_SIZE;
        query.offset = 0;
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let (page, sources) =
                    futures_util::join!(service.query(query.clone()), service.list_sources());
                if view.imp().generation.get() != generation {
                    return;
                }
                let (Ok(page), Ok(sources)) = (page, sources) else {
                    view.imp().results_stack.set_visible_child_name("error");
                    return;
                };
                // Counting the filter choices takes longer than the first page
                // of a large playlist, so the channels do not wait for it.
                view.apply_results(query.clone(), generation, page, !sources.is_empty());
                let (
                    source_options,
                    group_options,
                    language_options,
                    country_options,
                    region_options,
                ) = futures_util::join!(
                    service.filter_options(query.clone(), FilterDimension::Source),
                    service.filter_options(query.clone(), FilterDimension::Group),
                    service.filter_options(query.clone(), FilterDimension::Language),
                    service.filter_options(query.clone(), FilterDimension::Country),
                    service.filter_options(query.clone(), FilterDimension::Region),
                );
                if view.imp().generation.get() != generation {
                    return;
                }
                let (
                    Ok(source_options),
                    Ok(group_options),
                    Ok(language_options),
                    Ok(country_options),
                    Ok(region_options),
                ) = (
                    source_options,
                    group_options,
                    language_options,
                    country_options,
                    region_options,
                )
                else {
                    view.toast(&gettext("The filter choices could not be updated"));
                    return;
                };
                view.imp().suppress_controls.set(true);
                view.install_facets(
                    &query,
                    InstalledFacets {
                        sources,
                        source_options,
                        group_options,
                        language_options,
                        country_options,
                        region_options,
                    },
                );
                view.imp().suppress_controls.set(false);
            }
        ));
    }

    /// A compact status page can resize *after* GTK has assigned focus. A
    /// one-shot idle scroll races the later Adw.Stack transition and can leave
    /// the focused fallback physically below the display, despite a correct
    /// GTK focus owner. Check a bounded series of settled frames, and stop
    /// immediately if the user moves focus elsewhere. The adjustment is local
    /// to the owning scroller: it never changes action or channel identity.
    fn scroll_focused_button_into_view(button: &gtk::Button) {
        let weak = button.downgrade();
        let attempts = Cell::new(0_u8);
        glib::timeout_add_local(Duration::from_millis(24), move || {
            let Some(button) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !button.has_focus() {
                return glib::ControlFlow::Break;
            }
            let attempt = attempts.get() + 1;
            attempts.set(attempt);
            let next = if attempt >= 12 {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            };
            if !button.is_mapped() {
                return next;
            }
            let Some(scroll) = button
                .ancestor(gtk::ScrolledWindow::static_type())
                .and_downcast::<gtk::ScrolledWindow>()
            else {
                return glib::ControlFlow::Break;
            };
            if scroll.height() <= 0 {
                return next;
            }
            let Some(rect) = button.compute_bounds(scroll.upcast_ref::<gtk::Widget>()) else {
                return next;
            };
            let adjustment = scroll.vadjustment();
            // Put a newly offscreen action near the top of its scroller,
            // rather than barely inside the bottom edge: the containing
            // window's minimum height may exceed a 640x480 physical screen.
            let delta = if rect.y() < 8.0 {
                rect.y() - 8.0
            } else if rect.y() + rect.height() + 8.0 > scroll.height() as f32 {
                rect.y() - 12.0
            } else {
                0.0
            };
            if delta.abs() > 0.5 {
                let max = (adjustment.upper() - adjustment.page_size()).max(0.0);
                let new_value = (adjustment.value() + f64::from(delta)).clamp(0.0, max);
                if (new_value - adjustment.value()).abs() > 0.5 {
                    adjustment.set_value(new_value);
                }
            }
            next
        });
    }

    fn apply_results(
        &self,
        query: ChannelQuery,
        generation: u64,
        page: ChannelPage,
        has_sources: bool,
    ) {
        let imp = self.imp();
        let previously_selected = imp.selected_id.borrow().clone();
        let previous_index = imp.last_index.get();
        imp.suppress_controls.set(true);
        let total = page.total.min(u32::MAX as u64) as u32;
        let rows = imp.rows.get().expect("initialized rows");
        rows.reset(total);
        rows.insert_page(0, page.items);
        imp.count_label
            .set_label(&format!("{total} {}", gettext("channels")));
        if total == 0 {
            imp.expanded_id.replace(None);
            imp.pending_star_focus.replace(None);
            imp.show_all_button.set_visible(query.favourites_only);
            let active_filters = query.search.is_some()
                || query.source_id.is_some()
                || query.group != FacetSelection::Any
                || query.language != FacetSelection::Any
                || query.country != FacetSelection::Any
                || query.region != FacetSelection::Any;
            imp.empty_page.set_title(&if active_filters {
                gettext("No Matching Channels")
            } else if !has_sources {
                gettext("No My Channels Yet")
            } else {
                gettext("No Enabled Channels")
            });
            imp.empty_page.set_description(Some(&if active_filters {
                gettext("Change or clear the search and filters")
            } else {
                gettext("Use source management to enable channels or add a playlist")
            }));
            imp.results_stack.set_visible_child_name("empty");
        } else {
            imp.show_all_button.set_visible(false);
            imp.results_stack.set_visible_child_name("results");
            let fallback = previous_index.min(total - 1);
            imp.selection
                .get()
                .expect("selection")
                .set_selected(fallback);
        }
        imp.suppress_controls.set(false);
        if imp.restore_results_focus.replace(false) {
            if total == 0 {
                // Removing the last visible favourite must leave a usable
                // one-key exit rather than focus on a vanished virtual row.
                if query.favourites_only && imp.show_all_button.grab_focus() {
                    Self::scroll_focused_button_into_view(&imp.show_all_button);
                } else {
                    self.focus_search();
                }
            } else {
                imp.results_list.grab_focus();
            }
        }
        if total != 0 {
            if let Some(id) = previously_selected {
                self.select_channel_id(generation, query, id, previous_index);
            } else {
                let index = imp.selection.get().expect("selection").selected();
                self.request_page(index);
            }
        }
    }

    fn install_facets(&self, query: &ChannelQuery, facets: InstalledFacets) {
        let InstalledFacets {
            sources,
            source_options,
            group_options,
            language_options,
            country_options,
            region_options,
        } = facets;
        let imp = self.imp();
        let names: HashMap<&str, &str> = sources
            .iter()
            .map(|source| (source.id.as_str(), source.name.as_str()))
            .collect();
        let mut source_labels = vec![gettext("All sources")];
        let mut source_values = vec![None];
        for choice in source_options.choices {
            if let FacetValue::Known(id) = choice.value {
                if let Some(name) = names.get(id.as_str()) {
                    source_labels.push(format!("{} ({})", name, choice.count));
                    source_values.push(Some(id));
                }
            }
        }
        if let Some(id) = query.source_id.as_ref() {
            if !source_values.iter().any(|value| value.as_ref() == Some(id)) {
                source_labels.push(format!(
                    "{} (0)",
                    names
                        .get(id.as_str())
                        .map_or_else(|| gettext("Unavailable source"), |name| (*name).to_owned())
                ));
                source_values.push(Some(id.clone()));
            }
        }
        let source_index = source_values
            .iter()
            .position(|value| value == &query.source_id)
            .unwrap_or(0) as u32;

        let mut group_labels = vec![gettext("All groups")];
        let mut group_values = vec![FacetSelection::Any];
        for choice in group_options.choices {
            let (label, selection) = match choice.value {
                FacetValue::Known(name) => (name.clone(), FacetSelection::Value(name)),
                FacetValue::Unknown => (gettext("Unknown"), FacetSelection::Unknown),
            };
            group_labels.push(format!("{label} ({})", choice.count));
            group_values.push(selection);
        }
        if !group_values.contains(&query.group) {
            group_labels.push(format!("{} (0)", gettext("Previous group")));
            group_values.push(query.group.clone());
        }
        let group_index = group_values
            .iter()
            .position(|value| value == &query.group)
            .unwrap_or(0) as u32;

        imp.source_values.replace(source_values);
        imp.group_values.replace(group_values);
        self.update_dropdown(&imp.source_filter, &source_labels, source_index);
        self.update_dropdown(&imp.group_filter, &group_labels, group_index);
        let (language_labels, language_values, language_index) =
            Self::facet_dropdown(&gettext("All languages"), &query.language, language_options);
        let (country_labels, country_values, country_index) =
            Self::facet_dropdown(&gettext("All countries"), &query.country, country_options);
        let (region_labels, region_values, region_index) =
            Self::facet_dropdown(&gettext("All regions"), &query.region, region_options);
        let show_region = region_values
            .iter()
            .any(|value| matches!(value, FacetSelection::Value(_)))
            || query.region != FacetSelection::Any;
        imp.region_filter.set_visible(show_region);
        imp.language_values.replace(language_values);
        imp.country_values.replace(country_values);
        imp.region_values.replace(region_values);
        self.update_dropdown(&imp.language_filter, &language_labels, language_index);
        self.update_dropdown(&imp.country_filter, &country_labels, country_index);
        self.update_dropdown(&imp.region_filter, &region_labels, region_index);
        imp.sort_filter.set_selected(match query.sort {
            SortOrder::PlaylistOrder => 0,
            SortOrder::Name => 1,
            SortOrder::Group => 2,
        });
    }

    fn facet_dropdown(
        all: &str,
        selected: &FacetSelection,
        options: FilterOptions,
    ) -> (Vec<String>, Vec<FacetSelection>, u32) {
        let mut labels = vec![all.to_owned()];
        let mut values = vec![FacetSelection::Any];
        for choice in options.choices {
            let (label, value) = match choice.value {
                FacetValue::Known(value) => (value.clone(), FacetSelection::Value(value)),
                FacetValue::Unknown => (gettext("Unknown"), FacetSelection::Unknown),
            };
            labels.push(format!("{label} ({})", choice.count));
            values.push(value);
        }
        if !values.contains(selected) {
            labels.push(format!("{} (0)", gettext("Previous selection")));
            values.push(selected.clone());
        }
        let index = values
            .iter()
            .position(|value| value == selected)
            .unwrap_or(0) as u32;
        (labels, values, index)
    }

    fn select_channel_id(
        &self,
        generation: u64,
        query: ChannelQuery,
        id: ChannelId,
        fallback: u32,
    ) {
        let Some(service) = self.imp().service.borrow().clone() else {
            return;
        };
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let position = service.channel_position(query, &id).await;
                if view.imp().generation.get() != generation {
                    return;
                }
                let total = view.imp().rows.get().expect("rows").n_items();
                if total == 0 {
                    return;
                }
                let target = match position {
                    Ok(Some(position)) if position < total as u64 => position as u32,
                    Ok(None) => {
                        view.imp().pending_star_focus.replace(None);
                        fallback.min(total - 1)
                    }
                    _ => return,
                };
                view.imp()
                    .selection
                    .get()
                    .expect("selection")
                    .set_selected(target);
                view.request_page(target);
                view.imp()
                    .results_list
                    .scroll_to(target, gtk::ListScrollFlags::NONE, None);
                view.restore_pending_star_focus();
            }
        ));
    }

    fn request_page(&self, position: u32) {
        let imp = self.imp();
        let Some(rows) = imp.rows.get() else {
            return;
        };
        if position >= rows.n_items() {
            return;
        }
        let index = position / PAGE_SIZE;
        if rows.has_page(index) || !imp.in_flight.borrow_mut().insert(index) {
            return;
        }
        let Some(service) = imp.service.borrow().clone() else {
            return;
        };
        let generation = imp.generation.get();
        let mut query = imp.query.borrow().clone();
        query.offset = index.saturating_mul(PAGE_SIZE);
        query.limit = PAGE_SIZE;
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let response = service.query(query).await;
                if view.imp().generation.get() != generation {
                    return;
                }
                view.imp().in_flight.borrow_mut().remove(&index);
                if let Ok(response) = response {
                    view.imp()
                        .rows
                        .get()
                        .expect("rows")
                        .insert_page(index, response.items);
                    let selected = view.imp().selection.get().expect("selection").selected();
                    if selected / PAGE_SIZE == index {
                        if let Some(channel) =
                            view.imp().rows.get().and_then(|r| r.channel(selected))
                        {
                            view.imp().selected_id.replace(Some(channel.id));
                        }
                    }
                }
            }
        ));
    }

    fn setup_row(&self, item: &glib::Object) {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.set_margin_top(10);
        root.set_margin_bottom(10);
        root.set_margin_start(12);
        root.set_margin_end(12);
        root.add_css_class("tv-stream-channel-row");
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        // The logo overlay does not measure the picture's untrusted intrinsic
        // dimensions; a large original bitmap must never stretch the list.
        let logo_area = gtk::Overlay::new();
        logo_area.set_size_request(76, 72);
        logo_area.set_valign(gtk::Align::Center);
        let icon = gtk::Image::from_icon_name("tv-symbolic");
        icon.set_pixel_size(60);
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        logo_area.set_child(Some(&icon));
        let logo = gtk::Picture::new();
        logo.set_can_shrink(true);
        logo.set_content_fit(gtk::ContentFit::Contain);
        logo.set_halign(gtk::Align::Fill);
        logo.set_valign(gtk::Align::Fill);
        logo.set_visible(false);
        logo_area.add_overlay(&logo);
        header.append(&logo_area);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 6);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let title = gtk::Label::new(None);
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.add_css_class("tv-stream-channel-title");
        text.append(&title);
        let summary = gtk::Label::new(None);
        summary.set_xalign(0.0);
        summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
        summary.add_css_class("dim-label");
        summary.add_css_class("tv-stream-channel-summary");
        text.append(&summary);
        let epg_title = gtk::Label::new(None);
        epg_title.set_xalign(0.0);
        epg_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        epg_title.set_max_width_chars(64);
        epg_title.add_css_class("tv-stream-channel-summary");
        text.append(&epg_title);
        let epg_next = gtk::Label::new(None);
        epg_next.set_xalign(0.0);
        epg_next.set_ellipsize(gtk::pango::EllipsizeMode::End);
        epg_next.set_max_width_chars(64);
        epg_next.add_css_class("dim-label");
        text.append(&epg_next);
        let epg_progress = gtk::ProgressBar::new();
        epg_progress.set_show_text(false);
        epg_progress.set_visible(false);
        epg_progress.set_focusable(false);
        text.append(&epg_progress);
        header.append(&text);
        let star = gtk::Button::with_label("☆");
        star.set_tooltip_text(Some(&gettext("Add to favourites")));
        star.add_css_class("flat");
        star.add_css_class("circular");
        star.set_size_request(36, 36);
        star.set_valign(gtk::Align::Center);
        header.append(&star);
        root.append(&header);
        let reveal = gtk::Revealer::new();
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 5);
        let details = gtk::Label::new(None);
        details.set_wrap(true);
        details.set_xalign(0.0);
        details.set_selectable(false);
        actions.append(&details);
        let epg_status = gtk::Label::new(None);
        epg_status.set_xalign(0.0);
        epg_status.set_wrap(true);
        epg_status.add_css_class("dim-label");
        actions.append(&epg_status);
        let play = gtk::Button::with_label(&gettext("Play"));
        play.add_css_class("suggested-action");
        play.set_halign(gtk::Align::Start);
        actions.append(&play);
        let edit = gtk::Button::with_label(&gettext("Edit Metadata"));
        edit.set_halign(gtk::Align::Start);
        actions.append(&edit);
        let mapping = gtk::Button::with_label(&gettext("Programme mapping"));
        mapping.set_halign(gtk::Align::Start);
        // GTK can move logical focus into the expanded action column while
        // the bottom action is still clipped by the compact results viewport.
        // After the focused widget has been allocated, scroll just enough to
        // expose it; never change the channel selection or focus identity.
        mapping.connect_notify_local(Some("has-focus"), |button, _| {
            if button.has_focus() {
                TvStreamsView::scroll_focused_button_into_view(button);
            }
        });
        actions.append(&mapping);
        reveal.set_child(Some(&actions));
        root.append(&reveal);
        // Revealed action widgets are not necessarily mapped at the instant
        // ListView activates a collapsed row. Move focus only after GTK has
        // completed revealing this *same* bound, selected channel.
        reveal.connect_child_revealed_notify(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            item,
            move |revealer| {
                if !revealer.is_child_revealed() {
                    return;
                }
                let Some(id) = item
                    .item()
                    .and_downcast::<StreamSlot>()
                    .and_then(|slot| slot.channel())
                    .map(|channel| channel.id)
                else {
                    return;
                };
                let imp = view.imp();
                if imp.expanded_id.borrow().as_deref() != Some(id.as_str())
                    || imp.selected_id.borrow().as_deref() != Some(id.as_str())
                {
                    return;
                }
                let focused = view
                    .root()
                    .and_downcast::<gtk::Window>()
                    .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));
                if focused.is_some_and(|focused| {
                    view.contains_results_focus(&focused) && !focused.is::<gtk::Button>()
                }) {
                    view.focus_row_play(&id);
                }
            }
        ));
        play.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            item,
            move |_| view.play_position(item.position())
        ));
        edit.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            item,
            move |_| {
                if let Some(channel) = view
                    .imp()
                    .rows
                    .get()
                    .and_then(|r| r.channel(item.position()))
                {
                    #[cfg(test)]
                    view.imp()
                        .fake_edit_calls
                        .set(view.imp().fake_edit_calls.get() + 1);
                    view.edit_selected(channel.id);
                }
            }
        ));
        star.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            item,
            move |_| {
                if let Some(channel) = view
                    .imp()
                    .rows
                    .get()
                    .and_then(|rows| rows.channel(item.position()))
                {
                    view.toggle_row_star(channel.id);
                }
            }
        ));
        mapping.connect_clicked(glib::clone!(
            #[weak(rename_to = view)]
            self,
            #[weak]
            item,
            move |_| {
                if let Some(channel) = view
                    .imp()
                    .rows
                    .get()
                    .and_then(|r| r.channel(item.position()))
                {
                    #[cfg(test)]
                    view.imp()
                        .fake_mapping_calls
                        .set(view.imp().fake_mapping_calls.get() + 1);
                    super::editor::show_card_mapping_picker(&view, channel.id);
                }
            }
        ));
        item.set_child(Some(&root));
        self.imp().bindings.borrow_mut().insert(
            item.as_ptr() as usize,
            BoundRow {
                ui: RowUi {
                    title,
                    icon,
                    logo,
                    summary,
                    details,
                    epg_title,
                    epg_next,
                    epg_progress,
                    epg_status,
                    reveal,
                    play,
                    edit,
                    mapping,
                    star,
                },
                connection: None,
                request: None,
                next_update_at: None,
            },
        );
    }

    fn bind_row(&self, item: &glib::Object) {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(slot) = item.item().and_downcast::<StreamSlot>() else {
            return;
        };
        let key = item.as_ptr() as usize;
        self.unbind_row(item.upcast_ref());
        if let Some(binding) = self.imp().bindings.borrow_mut().get_mut(&key) {
            Self::paint_row(
                &binding.ui,
                &slot,
                self.imp().expanded_id.borrow().as_deref(),
            );
            let ui = binding.ui.clone();
            let weak_view = self.downgrade();
            let weak_slot = slot.downgrade();
            let handler = slot.connect_notify_local(Some("ready"), move |_, _| {
                if let (Some(view), Some(slot)) = (weak_view.upgrade(), weak_slot.upgrade()) {
                    Self::paint_row(&ui, &slot, view.imp().expanded_id.borrow().as_deref());
                    view.refresh_logo(&slot);
                    view.request_logo(key, &slot);
                    view.request_epg_for_slot(key, &slot);
                }
            });
            binding.connection = Some((slot.clone(), handler));
        }
        self.refresh_logo(&slot);
        self.request_logo(key, &slot);
        self.request_page(slot.position());
        self.request_epg_for_slot(key, &slot);
        // The same recycled slot may now hold a different playlist's row.
        // Restore by persistent channel identity only, after binding settles.
        if self.imp().pending_star_focus.borrow().is_some() {
            let weak = self.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(view) = weak.upgrade() {
                    view.restore_pending_star_focus();
                }
            });
        }
    }

    fn unbind_row(&self, item: &glib::Object) {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        self.imp().logos.borrow_mut().unbind(item.as_ptr() as usize);
        let mut action_had_focus = false;
        if let Some(binding) = self
            .imp()
            .bindings
            .borrow_mut()
            .get_mut(&(item.as_ptr() as usize))
        {
            action_had_focus = binding.ui.play.has_focus()
                || binding.ui.edit.has_focus()
                || binding.ui.mapping.has_focus()
                || binding.ui.star.has_focus();
            if let Some((_, token)) = binding.request.take() {
                token.store(true, Ordering::Release);
            }
            binding.next_update_at = None;
            if let Some((slot, handler)) = binding.connection.take() {
                slot.disconnect(handler);
            }
            binding.ui.logo.set_paintable(None::<&gtk::gdk::Texture>);
            binding.ui.logo.set_visible(false);
            binding.ui.icon.set_visible(true);
            binding.ui.title.set_text("");
            binding.ui.summary.set_text("");
            binding.ui.details.set_text("");
            Self::clear_epg(&binding.ui);
            binding.ui.reveal.set_reveal_child(false);
            binding.ui.play.set_sensitive(false);
            binding.ui.edit.set_sensitive(false);
            binding.ui.mapping.set_sensitive(false);
            binding.ui.star.set_sensitive(false);
        }
        if action_had_focus {
            self.imp().results_list.grab_focus();
        }
    }

    fn teardown_row(&self, item: &glib::Object) {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        self.unbind_row(item.upcast_ref());
        self.imp()
            .bindings
            .borrow_mut()
            .remove(&(item.as_ptr() as usize));
    }

    fn paint_row(ui: &RowUi, slot: &StreamSlot, expanded: Option<&str>) {
        let Some(channel) = slot.channel() else {
            ui.title.set_text(&gettext("Loading channel…"));
            ui.summary.set_text("");
            ui.details.set_text("");
            ui.reveal.set_reveal_child(false);
            ui.play.set_sensitive(false);
            ui.edit.set_sensitive(false);
            ui.mapping.set_sensitive(false);
            ui.star.set_sensitive(false);
            return;
        };
        ui.title.set_text(&channel.visible_name);
        let mut brief = Vec::new();
        if let Some(group) = channel.group.as_ref() {
            brief.push(group.as_str());
        }
        brief.push(&channel.source_name);
        ui.summary.set_text(&brief.join(" · "));
        let mut details = Vec::new();
        if !channel.languages.is_empty() {
            details.push(format!(
                "{}: {}",
                gettext("Language"),
                channel
                    .languages
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !channel.countries.is_empty() {
            details.push(format!(
                "{}: {}",
                gettext("Country"),
                channel
                    .countries
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(region) = &channel.region {
            details.push(format!(
                "{}: {}",
                gettext("Region"),
                region
                    .label
                    .as_deref()
                    .or(region.code.as_deref())
                    .unwrap_or("")
            ));
        }
        ui.details.set_text(&details.join(" · "));
        ui.reveal
            .set_reveal_child(expanded == Some(channel.id.as_str()));
        ui.play.set_sensitive(true);
        ui.edit.set_sensitive(true);
        ui.mapping.set_sensitive(true);
        ui.star.set_sensitive(true);
        ui.star
            .set_label(if channel.is_favourite { "★" } else { "☆" });
        ui.star.set_tooltip_text(Some(&if channel.is_favourite {
            gettext("Remove from favourites")
        } else {
            gettext("Add to favourites")
        }));
    }

    /// A single view-owned clock; no per-row timers, network polling or work on
    /// GTK's main thread. One independent persistent SQLite data_version reader
    /// catches successful commits by scheduled guide refresh and other views.
    // Launched by cfg(not(test)) production catalogue startup.
    #[cfg_attr(test, allow(dead_code))]
    fn start_epg_clock(&self) {
        let weak = self.downgrade();
        glib::timeout_add_local(Duration::from_secs(1), move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            view.tick_epg_clock();
            glib::ControlFlow::Continue
        });
    }

    fn utc_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs().min(i64::MAX as u64) as i64)
    }

    // Invoked from the production EPG timer above.
    #[cfg_attr(test, allow(dead_code))]
    fn tick_epg_clock(&self) {
        let imp = self.imp();
        let ticks = imp.epg_ticks.get().wrapping_add(1);
        imp.epg_ticks.set(ticks);
        let now = Self::utc_now();
        let due: Vec<_> = imp
            .bindings
            .borrow()
            .iter()
            .filter_map(|(key, bound)| {
                (bound.next_update_at.is_some_and(|deadline| deadline <= now))
                    .then(|| {
                        bound
                            .connection
                            .as_ref()
                            .map(|(slot, _)| (*key, slot.clone()))
                    })
                    .flatten()
            })
            .collect();
        for (key, slot) in due {
            self.request_epg_for_slot(key, &slot);
        }
        if !ticks.is_multiple_of(5) || imp.epg_poll_busy.replace(true) {
            return;
        }
        let Some(worker) = imp.projection.get().cloned() else {
            imp.epg_poll_busy.set(false);
            return;
        };
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let changed = worker.check_revision().await;
                view.imp().epg_poll_busy.set(false);
                // On observer errors, fail closed: clear any previously painted
                // information and let ordinary readers show Unavailable.
                if !matches!(changed, Ok(false)) {
                    view.epg_changed();
                }
            }
        ));
    }

    fn epg_deadline(result: &ProjectionOutcome, at: i64) -> i64 {
        if let ProjectionOutcome::Read(Ok(SemanticProgrammeState::Matched {
            page, now_next, ..
        })) = result
        {
            return next_projection_deadline(
                at,
                now_next
                    .as_ref()
                    .is_some_and(|value| value.current.is_some()),
                page.last_success_at,
                page.programmes
                    .iter()
                    .map(|item| (item.start_utc, item.stop_utc)),
            );
        }
        at.saturating_add(120)
    }

    /// All invalidations happen on GTK's main context, including results that
    /// finished their worker query but have not yet reached the paint callback.
    fn invalidate_epg(&self) {
        let imp = self.imp();
        imp.epg_generation
            .set(imp.epg_generation.get().wrapping_add(1));
        for binding in imp.bindings.borrow_mut().values_mut() {
            if let Some((_, cancelled)) = binding.request.take() {
                cancelled.store(true, Ordering::Release);
            }
            binding.next_update_at = None;
            Self::clear_epg(&binding.ui);
        }
    }

    /// Used after confirmation or a source-manager dialog closes; not a
    /// channel reload, and never changes selection or grabs keyboard focus.
    pub(crate) fn epg_changed(&self) {
        self.invalidate_epg();
        let slots: Vec<_> = self
            .imp()
            .bindings
            .borrow()
            .iter()
            .filter_map(|(key, bound)| {
                bound
                    .connection
                    .as_ref()
                    .map(|(slot, _)| (*key, slot.clone()))
            })
            .collect();
        for (key, slot) in slots {
            self.request_epg_for_slot(key, &slot);
        }
    }

    fn clear_epg(ui: &RowUi) {
        ui.epg_title.set_text("");
        ui.epg_title.set_tooltip_text(None);
        ui.epg_next.set_text("");
        ui.epg_next.set_tooltip_text(None);
        ui.epg_status.set_text("");
        ui.epg_status.set_tooltip_text(None);
        ui.epg_progress.set_visible(false);
        ui.epg_progress.set_fraction(0.0);
    }

    fn request_epg_for_slot(&self, key: usize, slot: &StreamSlot) {
        let Some(channel) = slot.channel() else {
            return;
        };
        let Some(worker) = self.imp().projection.get().cloned() else {
            return;
        };
        let imp = self.imp();
        let serial = imp.projection_serial.get().wrapping_add(1);
        imp.projection_serial.set(serial);
        let request = DeliveryKey {
            row_id: channel.id.clone(),
            view_generation: imp.generation.get(),
            binding_generation: serial,
            epg_generation: imp.epg_generation.get(),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut bindings = imp.bindings.borrow_mut();
            let Some(bound) = bindings.get_mut(&key) else {
                return;
            };
            if bound
                .connection
                .as_ref()
                .is_none_or(|(bound_slot, _)| bound_slot != slot)
            {
                return;
            }
            if let Some((_, old)) = bound.request.take() {
                old.store(true, Ordering::Release);
            }
            Self::clear_epg(&bound.ui);
            bound.next_update_at = None;
            bound.request = Some((request.clone(), cancelled.clone()));
        }
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                // Busy is not admitted and not queued. End this attempt and
                // let the ONE view timer resubmit only while the slot remains
                // bound; this creates no unbounded per-row retry coroutine.
                let at = Self::utc_now();
                let result = worker
                    .read(request.row_id.clone(), at, cancelled.clone())
                    .await;
                if cancelled.load(Ordering::Acquire)
                    || view.imp().generation.get() != request.view_generation
                    || view.imp().epg_generation.get() != request.epg_generation
                {
                    return;
                }
                if matches!(result, ProjectionOutcome::SourceChanged) {
                    // A different SQLite connection committed during the read.
                    // Invalidate all old callbacks before any stale paint.
                    view.epg_changed();
                    return;
                }
                let deadline = Self::epg_deadline(&result, at);
                let repaint_at = Self::utc_now();
                let mut bindings = view.imp().bindings.borrow_mut();
                let Some(bound) = bindings.get_mut(&key) else {
                    return;
                };
                let matches = bound.request.as_ref().is_some_and(|(current, token)| {
                    Arc::ptr_eq(token, &cancelled)
                        && current.current(
                            &request.row_id,
                            view.imp().generation.get(),
                            request.binding_generation,
                            view.imp().epg_generation.get(),
                        )
                }) && bound
                    .connection
                    .as_ref()
                    .and_then(|(slot, _)| slot.channel())
                    .is_some_and(|ch| ch.id == request.row_id);
                if matches {
                    if matches!(result, ProjectionOutcome::Busy) {
                        // No worker slot was taken. One view-owned tick will
                        // retry, not one indefinitely waiting future per row.
                        bound.next_update_at = Some(repaint_at.saturating_add(1));
                        Self::paint_epg(&bound.ui, result);
                    } else {
                        // Do not paint a pre-boundary Now snapshot after its stop.
                        // The one-second view clock will requery this still-bound
                        // slot, using a fresh UTC timestamp.
                        bound.next_update_at = Some(deadline);
                        if deadline > repaint_at {
                            Self::paint_epg(&bound.ui, result);
                        } else {
                            bound
                                .ui
                                .epg_status
                                .set_text(&gettext("Programme information updating"));
                        }
                    }
                }
            }
        ));
    }

    fn paint_epg(ui: &RowUi, result: ProjectionOutcome) {
        Self::clear_epg(ui);
        let status: String;
        match result {
            ProjectionOutcome::Busy => status = gettext("Programme lookup busy; retrying"),
            ProjectionOutcome::Cancelled | ProjectionOutcome::SourceChanged => return,
            ProjectionOutcome::Read(Err(_)) => {
                status = gettext("Programme information unavailable")
            }
            ProjectionOutcome::Read(Ok(state)) => match state {
                SemanticProgrammeState::Unconfigured => {
                    status = gettext("No programme guide selected")
                }
                SemanticProgrammeState::Disabled => {
                    status = gettext("Selected programme guide disabled")
                }
                SemanticProgrammeState::Unavailable => {
                    status = gettext("Guide not fetched or unavailable")
                }
                SemanticProgrammeState::Unmatched => {
                    status = gettext("No matching programme guide channel")
                }
                SemanticProgrammeState::AmbiguousMapping => {
                    status = gettext("Ambiguous channel mapping")
                }
                SemanticProgrammeState::MissingTarget => {
                    status = gettext("Saved guide channel is missing")
                }
                SemanticProgrammeState::SuggestionsUnavailable => {
                    status = gettext("Name suggestions unavailable for this guide");
                }
                SemanticProgrammeState::Suggested { .. } => {
                    status = gettext("Possible name match — not confirmed");
                }
                SemanticProgrammeState::Matched {
                    page,
                    now_next,
                    refresh_failed,
                    ..
                } => {
                    let zone = glib::TimeZone::local();
                    let mut current_range = None;
                    let mut current_ambiguous = false;
                    // Never fabricate Now/Next from an incomplete, stale,
                    // unknown or unproven guide, regardless of a bad projection.
                    let can_show = !page.truncated
                        && matches!(page.freshness, Freshness::Fresh | Freshness::Aging)
                        && matches!(page.coverage, Coverage::Partial { .. });
                    if can_show {
                        if let Some(data) = now_next {
                            if data.certainty == Certainty::Exact {
                                if let Some(current) = data.current {
                                    let text = format!("{}: {}", gettext("Now"), current.title);
                                    let range = programme_range_in_timezone(
                                        current.start_utc,
                                        current.stop_utc,
                                        &zone,
                                    );
                                    let row_label = format!("{} · {}", text, range);
                                    ui.epg_title.set_text(&row_label);
                                    ui.epg_title.set_tooltip_text(Some(&row_label));
                                    current_range = Some(range);
                                    if let Some(progress) = data
                                        .progress_fraction
                                        .filter(|p| p.is_finite() && (0.0..=1.0).contains(p))
                                    {
                                        ui.epg_progress.set_fraction(progress);
                                        ui.epg_progress.set_visible(true);
                                    }
                                }
                            } else if data.certainty == Certainty::Ambiguous {
                                current_ambiguous = true;
                            }
                            if !data.next_ambiguous {
                                if let Some(next) = data.next {
                                    let label = format!(
                                        "{}: {} ({})",
                                        gettext("Next"),
                                        next.title,
                                        programme_next_in_timezone(
                                            next.start_utc,
                                            page.start_utc.saturating_add(86_400),
                                            &zone,
                                        )
                                    );
                                    ui.epg_next.set_text(&label);
                                    ui.epg_next.set_tooltip_text(Some(&label));
                                }
                            }
                        }
                    }
                    status = compose_epg_status(
                        page.freshness,
                        &page.coverage,
                        page.truncated,
                        current_range.as_deref(),
                        current_ambiguous,
                        refresh_failed,
                    );
                }
            },
        }
        ui.epg_status.set_text(&status);
        ui.epg_status.set_tooltip_text(Some(&status));
    }

    fn refresh_logo(&self, slot: &StreamSlot) {
        let logo_url = slot.channel().and_then(|item| item.logo_url);
        let imp = self.imp();
        for binding in imp.bindings.borrow().values() {
            if !binding
                .connection
                .as_ref()
                .is_some_and(|(bound, _)| bound == slot)
            {
                continue;
            }

            // Never decode bundled SVG assets in the My Channels GTK bind
            // path: glycin-svg is synchronous there and can leave a large
            // playlist apparently frozen. Retain the same TV-sized frame.
            // The only image source is a previously validated raster texture.
            let texture = logo_url
                .as_ref()
                .and_then(|url| imp.logos.borrow().textures.get(url).cloned());
            if let Some(texture) = texture {
                binding.ui.logo.set_paintable(Some(&texture));
                binding.ui.logo.set_visible(true);
                binding.ui.icon.set_visible(false);
            } else {
                binding.ui.logo.set_paintable(None::<&gtk::gdk::Texture>);
                binding.ui.logo.set_visible(false);
                binding.ui.icon.set_visible(true);
                let hint = if logo_url.is_some() {
                    gettext("Channel logo unavailable")
                } else {
                    gettext("No logo supplied by playlist")
                };
                binding.ui.icon.set_tooltip_text(Some(&hint));
            }
        }
    }

    fn request_logo(&self, row: usize, slot: &StreamSlot) {
        let Some(url) = slot.channel().and_then(|channel| channel.logo_url) else {
            return;
        };
        if !super::logo::allowed_url(&url) {
            return;
        }
        if self.imp().logos.borrow_mut().admit(row, &url) {
            self.load_logo(url);
        }
    }

    /// The logo of every bound row, and whether that row is on the screen.
    fn bound_logos(&self) -> HashMap<String, bool> {
        let list = self.imp().results_list.upcast_ref::<gtk::Widget>();
        let height = list.height() as f32;
        let mut bound = HashMap::new();
        for binding in self.imp().bindings.borrow().values() {
            let Some(url) = binding
                .connection
                .as_ref()
                .and_then(|(slot, _)| slot.channel())
                .and_then(|channel| channel.logo_url)
            else {
                continue;
            };
            // The list is its own viewport.
            let visible = binding.ui.title.is_mapped()
                && binding
                    .ui
                    .title
                    .compute_bounds(list)
                    .is_some_and(|area| area.y() + area.height() > 0.0 && area.y() < height);
            *bound.entry(url).or_default() |= visible;
        }
        bound
    }

    /// The logo must have been admitted by `LogoState`.
    fn load_logo(&self, url: String) {
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let request = url.clone();
                let bytes =
                    crate::utils::tokio(async move { super::logo::load(request).await }).await;
                let mut state = view.imp().logos.borrow_mut();
                state.pending.remove(&url);
                if let Some(bytes) = bytes {
                    // Signature/dimension validation was completed before GTK decode.
                    let data = glib::Bytes::from(bytes.as_slice());
                    if let Ok(texture) = gtk::gdk::Texture::from_bytes(&data) {
                        state.insert(url.clone(), texture);
                    } else {
                        state.failed.insert(url.clone(), std::time::Instant::now());
                    }
                } else {
                    state.failed.insert(url.clone(), std::time::Instant::now());
                }
                // Negative cache remains bounded independently of the 10k list.
                if state.failed.len() > 256 {
                    state.failed.clear();
                }
                drop(state);
                // Repaint only rows still bound to this exact URL. A
                // completed download must never cascade into more requests
                // for every visible row: that caused image-cache churn and
                // flickering when a playlist had many large logos.
                let bound: Vec<StreamSlot> = view
                    .imp()
                    .bindings
                    .borrow()
                    .values()
                    .filter_map(|binding| binding.connection.as_ref().map(|(slot, _)| slot.clone()))
                    .filter(|slot| {
                        slot.channel().and_then(|item| item.logo_url).as_deref()
                            == Some(url.as_str())
                    })
                    .collect();
                for slot in bound {
                    view.refresh_logo(&slot);
                }
                let next = {
                    let bound = view.bound_logos();
                    view.imp().logos.borrow_mut().next_waiting(&bound)
                };
                if let Some(next) = next {
                    view.load_logo(next);
                }
            }
        ));
    }

    /// Return focus to the origin card action after OK/Back/Home/cancel, if
    /// virtualization has not removed it; otherwise return to the list.
    /// Snapshot the currently expanded, bound mapping action before an async
    /// picker load. A recycled row, source switch or reload invalidates it.
    pub(crate) fn card_mapping_context(&self, id: &str) -> Option<(u64, String)> {
        let imp = self.imp();
        if imp.expanded_id.borrow().as_deref() != Some(id)
            || imp.selected_id.borrow().as_deref() != Some(id)
        {
            return None;
        }
        let selected = imp.selection.get()?.selected();
        let channel = imp.rows.get()?.channel(selected)?;
        if channel.id != id {
            return None;
        }
        let bound = imp.bindings.borrow().values().any(|binding| {
            binding.connection.as_ref().is_some_and(|(slot, _)| {
                slot.position() == selected
                    && slot.channel().is_some_and(|row| {
                        row.id == channel.id && row.source_id == channel.source_id
                    })
                    && binding.ui.mapping.is_mapped()
                    && binding.ui.reveal.reveals_child()
            })
        });
        bound.then(|| (imp.generation.get(), channel.source_id))
    }

    pub(crate) fn restore_card_mapping_focus(&self, id: &str) {
        let imp = self.imp();
        // A picker can outlive a row or a playlist/source swap. Never return
        // keyboard focus to a recycled widget with an unrelated current owner.
        if imp.expanded_id.borrow().as_deref() == Some(id)
            && imp.selected_id.borrow().as_deref() == Some(id)
        {
            let action = imp.bindings.borrow().values().find_map(|bound| {
                let (slot, _) = bound.connection.as_ref()?;
                (slot.channel().is_some_and(|channel| channel.id == id)
                    && bound.ui.reveal.reveals_child()
                    && bound.ui.mapping.is_mapped())
                .then(|| bound.ui.mapping.clone())
            });
            if action.is_some_and(|button| button.grab_focus()) {
                return;
            }
        }
        if !imp.results_list.grab_focus()
            && (!imp.query.borrow().favourites_only || !imp.show_all_button.grab_focus())
        {
            self.focus_search();
        }
    }

    fn repaint_bound_rows(&self) {
        let expanded = self.imp().expanded_id.borrow().clone();
        for binding in self.imp().bindings.borrow().values() {
            if let Some((slot, _)) = &binding.connection {
                Self::paint_row(&binding.ui, slot, expanded.as_deref());
            }
        }
    }

    /// Only a currently bound, expanded, source-qualified row may receive
    /// Play focus. Virtualized positions alone are not durable identities.
    fn focus_row_play(&self, id: &str) -> bool {
        let play = self.imp().bindings.borrow().values().find_map(|binding| {
            let (slot, _) = binding.connection.as_ref()?;
            (slot.channel().is_some_and(|channel| channel.id == id)
                && binding.ui.reveal.reveals_child()
                && binding.ui.play.is_mapped()
                && binding.ui.play.is_sensitive())
            .then(|| binding.ui.play.clone())
        });
        play.is_some_and(|button| button.grab_focus())
    }

    fn activate_position(&self, position: u32) {
        let Some(channel) = self
            .imp()
            .rows
            .get()
            .and_then(|rows| rows.channel(position))
        else {
            self.request_page(position);
            return;
        };
        // The explicit Play button owns Return when it has focus.
        if self.imp().bindings.borrow().values().any(|binding| {
            binding.ui.play.has_focus()
                || binding.ui.edit.has_focus()
                || binding.ui.mapping.has_focus()
                || binding.ui.star.has_focus()
        }) {
            return;
        }
        // A ListView activation is an entry portal, never a playback command.
        // Only a separate activation of the focused Play button can start it.
        let id = channel.id;
        if self.imp().expanded_id.borrow().as_deref() != Some(id.as_str()) {
            self.imp().expanded_id.replace(Some(id.clone()));
            self.imp().selected_id.replace(Some(id.clone()));
            self.repaint_bound_rows();
        }
        // If mapped already, focus immediately; otherwise the Revealer's
        // child-revealed signal completes the same-ID focus transition.
        self.focus_row_play(&id);
    }

    fn play_position(&self, position: u32) {
        let Some(channel) = self
            .imp()
            .rows
            .get()
            .and_then(|rows| rows.channel(position))
        else {
            return;
        };
        if self.imp().expanded_id.borrow().as_deref() != Some(channel.id.as_str()) {
            return;
        }
        // Storage/parser constrain schemes; enforce it again at the presentation boundary.
        let safe = reqwest::Url::parse(&channel.stream_url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some());
        if !safe {
            return;
        }
        self.imp().selected_id.replace(Some(channel.id.clone()));
        #[cfg(test)]
        if self.imp().fake_player_enabled.get() {
            let calls = self.imp().fake_player_calls.get();
            self.imp().fake_player_calls.set(calls + 1);
            return;
        }
        // The virtualized row intentionally does not contain imported hints.
        // Resolve the full persisted detail only after Play is requested.
        let Some(service) = self.service() else {
            tracing::warn!("Selected channel details are unavailable for playback");
            return;
        };
        let id = channel.id;
        let uri = channel.stream_url;
        let generation = self.imp().generation.get();
        let serial = self.imp().play_serial.get().wrapping_add(1);
        self.imp().play_serial.set(serial);
        // Reserve before awaiting SQLite so a later Live/Mediathek request
        // invalidates this pending IPTV resolution across view boundaries.
        let application = TvApplication::get();
        let request_serial = application.begin_playback_request();
        spawn(glib::clone!(
            #[weak(rename_to = view)]
            self,
            async move {
                let result = service.channel_detail(&id).await;
                let imp = view.imp();
                if !application.playback_request_is_current(request_serial)
                    || imp.generation.get() != generation
                    || imp.play_serial.get() != serial
                    || imp.selected_id.borrow().as_deref() != Some(id.as_str())
                {
                    return;
                }
                let Ok(detail) = result else {
                    // Never emit storage errors, channel URLs or imported values.
                    tracing::warn!("Unable to load selected channel for playback");
                    view.toast(&gettext("The channel could not be loaded for playback"));
                    return;
                };
                if detail.effective.id != id || detail.effective.stream_url != uri {
                    // The stream was edited while the asynchronous query ran.
                    view.toast(&gettext("The channel has changed. Select it again."));
                    view.reload();
                    return;
                }
                let video = VideoInfo::Stream {
                    title: detail.effective.visible_name,
                    uri: detail.effective.stream_url,
                    headers: StreamHeaders::imported(
                        detail.imported.user_agent,
                        detail.imported.referer,
                    ),
                };
                application.play_requested(video, request_serial).await;
            }
        ));
    }

    pub fn show_add(&self) {
        super::management::show_add_menu(self);
    }

    pub fn show_manager(&self) {
        super::management::show_manager(self);
    }

    pub(crate) fn remember_source_manager(
        &self,
        list: &gtk::ListBox,
        status: &gtk::Label,
        add: &gtk::Button,
    ) {
        let imp = self.imp();
        imp.manager_list.replace(Some(list.downgrade()));
        imp.manager_add.replace(Some(add.downgrade()));
        imp.manager_status.replace(Some(status.downgrade()));
        imp.manager_focus.replace(None);
    }

    // An action's GTK widget is destroyed on every manager reload. Retain only
    // its stable source ID, semantic action slot and previous row position.
    pub(crate) fn set_manager_focus(&self, id: &str, action: usize, index: i32) {
        if !self.imp().manager_rebuilding.get() {
            self.imp()
                .manager_focus
                .replace(Some((id.to_owned(), action, index)));
        }
    }

    pub(crate) fn manager_focus(&self) -> Option<(String, usize, i32)> {
        self.imp().manager_focus.borrow().clone()
    }

    pub(crate) fn live_source_manager_list(&self) -> Option<gtk::ListBox> {
        self.imp()
            .manager_list
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
    }

    pub(crate) fn manager_rebuilding(&self, rebuilding: bool) {
        self.imp().manager_rebuilding.set(rebuilding);
    }

    pub(crate) fn manager_header_add(&self) -> Option<gtk::Button> {
        self.imp()
            .manager_add
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
    }

    pub(crate) fn focus_empty_source_manager(&self) {
        if let Some(add) = self.manager_header_add() {
            add.grab_focus();
        }
    }

    pub(crate) fn forget_source_manager(&self) {
        let imp = self.imp();
        imp.manager_list.replace(None);
        imp.manager_add.replace(None);
        imp.manager_status.replace(None);
        imp.manager_focus.replace(None);
        imp.manager_rebuilding.set(false);
        self.next_manager_generation();
    }

    pub(crate) fn next_manager_generation(&self) -> u64 {
        let imp = self.imp();
        let generation = imp.manager_generation.get().wrapping_add(1);
        imp.manager_generation.set(generation);
        generation
    }

    pub(crate) fn manager_generation(&self) -> u64 {
        self.imp().manager_generation.get()
    }

    pub(crate) fn refresh_source_manager(&self) {
        let imp = self.imp();
        let list = imp
            .manager_list
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade);
        let status = imp
            .manager_status
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade);
        if let (Some(list), Some(status), Some(service)) = (list, status, self.service()) {
            super::management::load_manager(self, &service, &list, &status);
        }
    }

    pub(crate) fn source_mutated(&self) {
        self.reload();
        self.refresh_source_manager();
    }

    #[cfg(test)]
    pub(crate) fn source_manager_install_test_service(&self, service: StreamsService) {
        self.imp().service.replace(Some(service));
    }

    #[cfg(test)]
    pub(crate) fn source_manager_test_manage_button(&self) -> gtk::Button {
        self.imp().manage_button.get()
    }

    #[cfg(test)]
    pub(crate) fn source_manager_test_manager_list(&self) -> Option<gtk::ListBox> {
        self.imp()
            .manager_list
            .borrow()
            .as_ref()
            .and_then(glib::WeakRef::upgrade)
    }

    pub(crate) fn service(&self) -> Option<StreamsService> {
        self.imp().service.borrow().clone()
    }

    pub(crate) fn edit_selected(&self, id: ChannelId) {
        super::editor::show_metadata_editor(self, id);
    }

    /// Exercises the actual GtkListView activate signal with a fabricated
    /// channel and a fake player. No network/DB/mpv process is used.
    #[cfg(test)]
    pub(crate) fn assert_fake_player_navigation(&self) {
        use super::model::ChannelEffective;
        use std::{collections::BTreeSet, time::Instant};
        // An *unallocated/unmapped* GtkListView has no viewport and may
        // request every row while measuring its natural size. Benchmark the
        // lazy data model detached from that GTK size-request artifact;
        // real mapped viewport/TV performance still needs device validation.
        let model = StreamRows::new();
        for count in [100, 1_000, 10_000, 15_000] {
            let start = Instant::now();
            model.reset(count);
            assert_eq!(model.n_items(), count);
            assert_eq!(model.created_slots(), 0, "model allocated all slots");
            let last = model.item(count - 1).expect("far channel position");
            let slot = last.downcast::<StreamSlot>().expect("slot object");
            assert_eq!(slot.position(), count - 1);
            assert_eq!(
                model.created_slots(),
                1,
                "far lookup allocated more than one"
            );
            assert_eq!(model.cached_pages(), 0);
            eprintln!(
                "LAZY_STREAM_MODEL detached {count} positions: 1 slot, duration={:?}",
                start.elapsed()
            );
        }
        let rows = self.imp().rows.get().expect("rows");
        let id = uuid::Uuid::new_v4().to_string();
        let channel = ChannelEffective {
            id: id.clone(),
            source_id: uuid::Uuid::new_v4().to_string(),
            source_name: "Fabricated Source".into(),
            visible_name: "Fabricated Channel".into(),
            stream_url: "https://example.invalid/fake.m3u8".into(),
            group: Some("News".into()),
            languages: BTreeSet::new(),
            countries: BTreeSet::new(),
            region: None,
            logo_url: None,
            channel_number: None,
            has_user_overrides: false,
            is_favourite: false,
        };
        rows.reset(1);
        rows.insert_page(0, vec![channel]);
        self.imp().fake_player_enabled.set(true);
        self.imp().fake_player_calls.set(0);
        self.imp()
            .results_list
            .emit_by_name::<()>("activate", &[&0u32]);
        assert_eq!(
            self.imp().expanded_id.borrow().as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            self.imp().fake_player_calls.get(),
            0,
            "first Enter must never play"
        );
        self.imp()
            .results_list
            .emit_by_name::<()>("activate", &[&0u32]);
        assert_eq!(
            self.imp().fake_player_calls.get(),
            0,
            "a second list activation cannot bypass the Play button"
        );
        self.play_position(0); // The explicit Play button's single callback.
        assert_eq!(self.imp().fake_player_calls.get(), 1);
        assert!(self.collapse_expanded());
        assert!(!self.collapse_expanded());
        self.play_position(0);
        assert_eq!(
            self.imp().fake_player_calls.get(),
            1,
            "collapsed row cannot play"
        );
        assert_eq!(
            self.imp().selected_id.borrow().as_deref(),
            Some(id.as_str())
        );
        assert!(self.contains_results_focus(self.imp().results_list.upcast_ref()));
        assert!(!self.contains_results_focus(self.imp().search_entry.upcast_ref()));
    }

    /// Three fabricated rows in the real virtualized ListView, with no provider
    /// fetch or media process. Window tests must present/map the parent first.
    #[cfg(test)]
    pub(crate) fn install_remote_action_test_rows(&self) -> [String; 3] {
        use super::model::ChannelEffective;
        use std::collections::BTreeSet;

        let channels: Vec<_> = [
            "First fabricated channel",
            "Middle fabricated channel",
            "Last fabricated channel",
        ]
        .into_iter()
        .map(|name| ChannelEffective {
            id: uuid::Uuid::new_v4().to_string(),
            source_id: uuid::Uuid::new_v4().to_string(),
            source_name: "Fabricated Source".into(),
            visible_name: name.into(),
            stream_url: "https://example.invalid/fake.m3u8".into(),
            group: None,
            languages: BTreeSet::new(),
            countries: BTreeSet::new(),
            region: None,
            logo_url: None,
            channel_number: None,
            has_user_overrides: false,
            is_favourite: false,
        })
        .collect();
        let ids = [
            channels[0].id.clone(),
            channels[1].id.clone(),
            channels[2].id.clone(),
        ];
        let imp = self.imp();
        let rows = imp.rows.get().expect("rows");
        rows.reset(3);
        rows.insert_page(0, channels);
        imp.results_stack.set_visible_child_name("results");
        imp.selection.get().expect("selection").set_selected(0);
        imp.selected_id.replace(Some(ids[0].clone()));
        imp.expanded_id.replace(None);
        imp.fake_player_enabled.set(true);
        imp.fake_player_calls.set(0);
        imp.fake_edit_calls.set(0);
        imp.fake_mapping_calls.set(0);
        self.repaint_bound_rows();
        ids
    }

    /// Attach a disposable service-backed SQLite catalogue to this mapped
    /// view, including the remembered favourites-only preference.
    #[cfg(test)]
    pub(crate) fn install_remote_action_test_service(
        &self,
        service: StreamsService,
        favourites_only: bool,
    ) {
        self.imp().service.replace(Some(service));
        self.imp().query.borrow_mut().favourites_only = favourites_only;
        self.imp().fake_player_enabled.set(true);
        self.update_favourites_mode_button();
        self.reload();
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_visible_count(&self) -> u32 {
        self.imp().rows.get().expect("rows").n_items()
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_row_star(&self, id: &str) -> Option<gtk::Button> {
        self.imp().bindings.borrow().values().find_map(|bound| {
            let (slot, _) = bound.connection.as_ref()?;
            slot.channel()
                .filter(|row| row.id == id)
                .and_then(|_| bound.ui.star.is_mapped().then(|| bound.ui.star.clone()))
        })
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_favourite_buttons(&self) -> (gtk::Button, gtk::Button) {
        (
            self.imp().favourites_button.get().clone(),
            self.imp().show_all_button.get().clone(),
        )
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_select(&self, position: u32) {
        let imp = self.imp();
        assert!(imp
            .rows
            .get()
            .is_some_and(|rows| rows.channel(position).is_some()));
        self.collapse_expanded();
        imp.selection
            .get()
            .expect("selection")
            .set_selected(position);
        if let Some(id) = imp
            .rows
            .get()
            .and_then(|rows| rows.channel(position))
            .map(|ch| ch.id)
        {
            imp.selected_id.replace(Some(id));
        }
        imp.results_list
            .scroll_to(position, gtk::ListScrollFlags::NONE, None);
        imp.results_list.grab_focus();
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_buttons(&self) -> Option<[gtk::Button; 3]> {
        let position = self.imp().selection.get()?.selected();
        self.imp().bindings.borrow().values().find_map(|binding| {
            let (slot, _) = binding.connection.as_ref()?;
            (slot.position() == position).then(|| {
                [
                    binding.ui.play.clone(),
                    binding.ui.edit.clone(),
                    binding.ui.mapping.clone(),
                ]
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_activate(&self) {
        let selected = self.imp().selection.get().expect("selection").selected();
        self.imp()
            .results_list
            .emit_by_name::<()>("activate", &[&selected]);
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_state(&self) -> String {
        let imp = self.imp();
        let bound: Vec<_> = imp
            .bindings
            .borrow()
            .values()
            .filter_map(|binding| {
                let (slot, _) = binding.connection.as_ref()?;
                Some((
                    slot.position(),
                    slot.channel().map(|channel| channel.id),
                    binding.ui.reveal.reveals_child(),
                    binding.ui.reveal.is_mapped(),
                ))
            })
            .collect();
        format!(
            "selected={:?} expanded={:?} rows0={:?} bound={bound:?}",
            imp.selection.get().map(|selection| selection.selected()),
            imp.expanded_id.borrow().as_deref(),
            imp.rows
                .get()
                .and_then(|rows| rows.channel(0))
                .map(|channel| channel.id),
        )
    }

    /// Verify the GTK focus widget really belongs to the source-qualified
    /// selected row, not merely to some other descendant of the ListView.
    #[cfg(test)]
    pub(crate) fn assert_remote_action_focus_owner(&self, focused: &gtk::Widget, id: &str) {
        let imp = self.imp();
        let selected = imp.selection.get().expect("selection").selected();
        let row = imp
            .rows
            .get()
            .expect("rows")
            .channel(selected)
            .expect("selected row");
        assert_eq!(row.id, id, "selected GTK row has another identity");
        assert_eq!(imp.selected_id.borrow().as_deref(), Some(id));
        let binding = imp.bindings.borrow();
        let owner = binding
            .values()
            .find(|bound| {
                bound.connection.as_ref().is_some_and(|(slot, _)| {
                    slot.position() == selected
                        && slot.channel().is_some_and(|channel| {
                            channel.id == id && channel.source_id == row.source_id
                        })
                        && bound.ui.star.is_mapped()
                })
            })
            .expect("source-qualified owner must be bound and mapped");
        let row_root = owner
            .ui
            .star
            .parent()
            .and_then(|header| header.parent())
            .expect("bound card root");
        // GTK can focus the virtual ListItem container rather than its child
        // after exiting an action. Check that exact owner's item container,
        // never accept an arbitrary descendant of the entire results list.
        let item = row_root.parent().expect("bound ListItem widget");
        let list = imp.results_list.upcast_ref::<gtk::Widget>();
        assert!(
            (focused == list && imp.results_list.has_focus())
                || focused == &row_root
                || focused.is_ancestor(&row_root)
                || (item != list.clone() && (focused == &item || focused.is_ancestor(&item))),
            "focus belongs to another source-qualified GTK row: widget={}",
            focused.type_().name()
        );
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_selected_id(&self) -> Option<ChannelId> {
        self.imp().selected_id.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_counts(&self) -> (usize, usize, usize) {
        let imp = self.imp();
        (
            imp.fake_player_calls.get(),
            imp.fake_edit_calls.get(),
            imp.fake_mapping_calls.get(),
        )
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_status(&self, status: &str) {
        let position = self.imp().selection.get().expect("selection").selected();
        for binding in self.imp().bindings.borrow().values() {
            if binding
                .connection
                .as_ref()
                .is_some_and(|(slot, _)| slot.position() == position)
            {
                binding.ui.epg_status.set_text(status);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn remote_action_test_rebind(&self) {
        let imp = self.imp();
        let rows = imp.rows.get().expect("rows");
        let channels: Vec<_> = (0..3).filter_map(|n| rows.channel(n)).collect();
        assert_eq!(channels.len(), 3);
        rows.reset(3);
        rows.insert_page(0, channels);
    }

    /// Match the virtualized list and its focused descendants, including
    /// expanded Play/Edit buttons. Never depend on a recycled row's identity.
    pub fn contains_results_focus(&self, focused: &gtk::Widget) -> bool {
        let list = self.imp().results_list.upcast_ref::<gtk::Widget>();
        focused == list || focused.is_ancestor(list)
    }

    #[cfg(test)]
    pub(crate) fn show_and_focus_test_results(&self) -> bool {
        self.imp().results_stack.set_visible_child_name("results");
        self.imp().results_list.grab_focus()
    }

    /// Check the real widget that receives Up from row zero, and confirm it
    /// lives under the scoped CSS focus styling used by this toolbar. A
    /// successful grab_focus alone does not imply a visible TV indicator.
    #[cfg(test)]
    pub(crate) fn assert_remote_toolbar_focus_styled(&self) {
        let imp = self.imp();
        let toolbar = imp
            .search_entry
            .parent()
            .and_then(|row| row.parent())
            .expect("search toolbar");
        assert!(toolbar.has_css_class("tv-streams-controls"));
        assert!(imp.add_button.has_focus(), "Up must focus Add Playlist");
        for control in [
            imp.search_entry.upcast_ref::<gtk::Widget>(),
            imp.keyboard_button.upcast_ref(),
            imp.source_filter.upcast_ref(),
            imp.group_filter.upcast_ref(),
            imp.sort_filter.upcast_ref(),
            imp.language_filter.upcast_ref(),
            imp.country_filter.upcast_ref(),
            imp.clear_button.upcast_ref(),
            imp.manage_button.upcast_ref(),
            imp.add_button.upcast_ref(),
        ] {
            assert!(
                control.is_ancestor(&toolbar),
                "toolbar control outside focus styling"
            );
        }
    }

    pub fn focus_search(&self) {
        if !self.imp().search_entry.grab_focus() {
            self.imp().add_button.grab_focus();
        }
    }

    /// Actual focusable toolbar widgets only; the Channels count label is
    /// excluded. Hidden dynamic region controls are filtered by the router.
    pub fn toolbar_focus_targets(&self) -> Vec<gtk::Widget> {
        let imp = self.imp();
        vec![
            imp.search_entry.get().upcast(),
            imp.source_filter.get().upcast(),
            imp.group_filter.get().upcast(),
            imp.sort_filter.get().upcast(),
            imp.language_filter.get().upcast(),
            imp.country_filter.get().upcast(),
            imp.region_filter.get().upcast(),
            imp.clear_button.get().upcast(),
            imp.favourites_button.get().upcast(),
            imp.manage_button.get().upcast(),
            imp.add_button.get().upcast(),
            // Spatial navigation uses mapped geometry, not vector ordering.
            // Preserve the existing filter indices in read-only router tests.
            imp.keyboard_button.get().upcast(),
        ]
    }

    pub fn focus_first_result(&self) -> bool {
        if self.imp().rows.get().is_some_and(|rows| rows.n_items() > 0) {
            self.imp().results_list.grab_focus()
        } else {
            false
        }
    }

    /// D-pad path for *only* the selected, bound, expanded My Channels row.
    /// No action can be focused through a stale/recycled slot or a closed reveal.
    /// Window capture routes here before its historical Left -> page switcher.
    pub fn focus_expanded_action_key(&self, focused: &gtk::Widget, key: gtk::gdk::Key) -> bool {
        if !matches!(
            key,
            gtk::gdk::Key::Up | gtk::gdk::Key::Down | gtk::gdk::Key::Left | gtk::gdk::Key::Right
        ) || !self.contains_results_focus(focused)
        {
            return false;
        }
        let imp = self.imp();
        let Some(position) = imp.selection.get().map(|selection| selection.selected()) else {
            return false;
        };
        let Some(channel) = imp.rows.get().and_then(|rows| rows.channel(position)) else {
            return false;
        };
        // A collapsed channel's star is an explicit Left portal: Right/OK
        // remains the primary Play entry. Left from the star returns to the
        // same logical row without toggling its expanded state.
        let star = imp.bindings.borrow().values().find_map(|binding| {
            let (slot, _) = binding.connection.as_ref()?;
            (slot.channel().is_some_and(|row| row.id == channel.id)
                && binding.ui.star.is_mapped()
                && binding.ui.star.is_sensitive())
            .then(|| binding.ui.star.clone())
        });
        if let Some(star) = star.as_ref() {
            if focused == star.upcast_ref::<gtk::Widget>()
                || focused.is_ancestor(star.upcast_ref::<gtk::Widget>())
            {
                return match key {
                    // In an expanded card, the star is one Right from Play;
                    // the inverse Left must return to that same Play action.
                    gtk::gdk::Key::Left
                        if imp.expanded_id.borrow().as_deref() == Some(channel.id.as_str()) =>
                    {
                        self.focus_row_play(&channel.id)
                    }
                    gtk::gdk::Key::Left | gtk::gdk::Key::Right => imp.results_list.grab_focus(),
                    _ => false,
                };
            }
        }
        if imp.expanded_id.borrow().as_deref() != Some(channel.id.as_str()) {
            if !focused.is::<gtk::Button>() {
                if key == gtk::gdk::Key::Left {
                    return star.is_some_and(|button| button.grab_focus());
                }
                if key == gtk::gdk::Key::Right {
                    self.activate_position(position);
                    return true;
                }
            }
            return false;
        }
        // Only the current selection's actually bound widgets may be targeted.
        // Clone GTK handles before grabbing focus (focus can reenter GTK).
        let buttons = imp.bindings.borrow().values().find_map(|binding| {
            let (slot, _) = binding.connection.as_ref()?;
            if slot.position() != position
                || slot.channel().as_ref().map(|c| c.id.as_str()) != Some(channel.id.as_str())
                || !binding.ui.reveal.reveals_child()
            {
                return None;
            }
            let ui = &binding.ui;
            let buttons = [ui.play.clone(), ui.edit.clone(), ui.mapping.clone()];
            buttons
                .iter()
                .all(|button| button.is_mapped() && button.is_visible() && button.is_sensitive())
                .then_some(buttons)
        });
        let Some(buttons) = buttons else {
            return false;
        };
        let action = buttons.iter().position(|button| {
            focused == button.upcast_ref::<gtk::Widget>()
                || focused.is_ancestor(button.upcast_ref::<gtk::Widget>())
        });
        if let Some(index) = action {
            return match key {
                gtk::gdk::Key::Left => imp.results_list.grab_focus(),
                gtk::gdk::Key::Up if index == 0 => imp.results_list.grab_focus(),
                gtk::gdk::Key::Up => buttons[index - 1].grab_focus(),
                gtk::gdk::Key::Down if index == buttons.len() - 1 => imp.results_list.grab_focus(),
                gtk::gdk::Key::Down => buttons[index + 1].grab_focus(),
                // The primary Play action's Right enters the favourite
                // star directly, with Star Left restoring Play. Secondary
                // actions keep their established Right-in-group semantics.
                gtk::gdk::Key::Right if index == 0 => {
                    star.is_some_and(|button| button.grab_focus())
                }
                gtk::gdk::Key::Right => true,
                _ => false,
            };
        }
        // The expanded row also needs a *remote* route to its star.
        // Previously only a Tab loop could reach this mapped button.
        // Left from Play still returns to the row, and a second Left
        // reaches the star without toggling Play or changing selection.
        if key == gtk::gdk::Key::Left && !focused.is::<gtk::Button>() {
            return star.is_some_and(|button| button.grab_focus());
        }
        // Preserve the existing row Up/Down/OK behavior. A single Right on
        // the selected expanded row enters Play without Tab or a pointer.
        key == gtk::gdk::Key::Right && buttons[0].grab_focus()
    }

    pub fn focus_vertical_navigation(&self, focused: &gtk::Widget, key: gtk::gdk::Key) -> bool {
        if !matches!(key, gtk::gdk::Key::Up | gtk::gdk::Key::Down) {
            return false;
        }
        let imp = self.imp();
        let controls: [&gtk::Widget; 12] = [
            imp.search_entry.upcast_ref(),
            imp.keyboard_button.upcast_ref(),
            imp.source_filter.upcast_ref(),
            imp.group_filter.upcast_ref(),
            imp.language_filter.upcast_ref(),
            imp.country_filter.upcast_ref(),
            imp.region_filter.upcast_ref(),
            imp.sort_filter.upcast_ref(),
            imp.clear_button.upcast_ref(),
            imp.manage_button.upcast_ref(),
            imp.add_button.upcast_ref(),
            imp.results_list.upcast_ref(),
        ];
        for (index, widget) in controls.iter().enumerate() {
            if *widget != focused && !focused.is_ancestor(*widget) {
                continue;
            }
            if index == controls.len() - 1 {
                // GTK owns row-to-row movement. Only escape from the first row.
                if key == gtk::gdk::Key::Up
                    && imp.selection.get().is_some_and(|s| s.selected() == 0)
                {
                    return controls[controls.len() - 2].grab_focus();
                }
                return false;
            }
            if key == gtk::gdk::Key::Up {
                return controls[..index]
                    .iter()
                    .rev()
                    .find(|w| w.is_visible() && w.is_sensitive())
                    .is_some_and(|w| w.grab_focus());
            }
            let next = index + 1;
            if next == controls.len() - 1 && imp.rows.get().is_some_and(|rows| rows.n_items() == 0)
            {
                return imp.add_button.grab_focus();
            }
            return controls[next..]
                .iter()
                .find(|w| w.is_visible() && w.is_sensitive())
                .is_some_and(|w| w.grab_focus());
        }
        false
    }

    pub fn collapse_expanded(&self) -> bool {
        if self.imp().expanded_id.borrow_mut().take().is_none() {
            return false;
        }
        self.repaint_bound_rows();
        self.imp().results_list.grab_focus();
        true
    }

    pub fn restore_selection_by_id(&self) {
        let id = self.imp().selected_id.borrow().clone();
        let generation = self.imp().generation.get();
        if let Some(id) = id {
            let query = self.imp().query.borrow().clone();
            self.select_channel_id(generation, query, id, self.imp().last_index.get());
        }
        self.imp().results_list.grab_focus();
    }
}
