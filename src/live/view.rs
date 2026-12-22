// SPDX-FileCopyrightText: David Cabot <d-k-bo@mailbox.org>
// SPDX-FileCopyrightText: 2026 Televido contributors
// SPDX-FileContributor: Claude (Anthropic)
// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashMap,
    sync::Arc,
    time::Duration,
};

use adw::{gio, glib, gtk, prelude::*, subclass::prelude::*};
use futures_util::StreamExt;
use gettextrs::gettext;

use crate::{
    application::TvApplication,
    settings::TvSettings,
    utils::{spawn, tokio},
    zapp::{ChannelId, ChannelInfo, Show, ShowsResult, Zapp},
};

use super::{card::TvLiveCard, channels::ChannelObject, filter::channel_filter};

/// The number of programme requests that run at the same time.
const MAX_PARALLEL_REQUESTS: usize = 6;
/// How often the view looks for programmes that have ended.
const PROGRAMME_CHECK_SECONDS: u64 = 30;
/// Upstream may publish the next programme a little late. Keep showing the one
/// that has just ended for this long instead of an empty card.
const ENDED_PROGRAMME_GRACE_SECONDS: i64 = 600;
const FIRST_RETRY_SECONDS: i64 = 60;
const LONGEST_RETRY_SECONDS: i64 = 3600;

fn unix_now() -> i64 {
    glib::DateTime::now_utc().map_or(0, |now| now.to_unix())
}

fn is_outdated(end_time: i64, now: i64) -> bool {
    end_time + ENDED_PROGRAMME_GRACE_SECONDS <= now
}

/// The programme that is on air, or the one that has just ended. A programme
/// that starts later is not the current one.
fn current_show(shows: &[Show], now: i64) -> Option<&Show> {
    let started = || {
        shows
            .iter()
            .filter(|show| show.start_time.unix_timestamp() <= now)
    };
    started()
        .filter(|show| show.end_time.unix_timestamp() > now)
        .max_by_key(|show| show.start_time)
        .or_else(|| {
            started()
                .filter(|show| !is_outdated(show.end_time.unix_timestamp(), now))
                .max_by_key(|show| show.end_time)
        })
}

/// The start of the next programme, if upstream already knows it.
fn next_start(shows: &[Show], now: i64) -> Option<i64> {
    shows
        .iter()
        .map(|show| show.start_time.unix_timestamp())
        .filter(|&start| start > now)
        .min()
}

/// When to ask again for the programme of each channel. Successful requests are
/// tied to the end of the programme, so a channel costs one request per show.
/// Repeated requests without a newer programme back off up to one hour.
#[derive(Debug, Default)]
struct ProgrammeRetries(HashMap<String, (u32, i64)>);

impl ProgrammeRetries {
    fn is_due(&self, id: &str, end_time: i64, now: i64) -> bool {
        end_time <= now && self.0.get(id).is_none_or(|&(_, next)| next <= now)
    }

    /// `spread` keeps channels whose programmes end together, and all other
    /// installations, from asking at the same moment. `next_start` ends a gap
    /// between two programmes earlier than the backoff would.
    fn record(&mut self, id: &str, end_time: i64, next_start: Option<i64>, now: i64, spread: i64) {
        if end_time > now {
            self.0.insert(id.to_owned(), (0, end_time + spread));
            return;
        }
        let attempts = self.0.get(id).map_or(0, |&(attempts, _)| attempts);
        let delay = FIRST_RETRY_SECONDS
            .saturating_mul(1 << attempts.min(6))
            .min(LONGEST_RETRY_SECONDS)
            .min(next_start.map_or(i64::MAX, |start| (start - now).max(0)));
        self.0.insert(
            id.to_owned(),
            (attempts.saturating_add(1), now + delay + spread),
        );
    }
}

/// The programme of a channel is optional: a failing request yields `None`.
async fn fetch_shows(client: Arc<Zapp>, ids: Vec<ChannelId>) -> Vec<Option<Vec<Show>>> {
    futures_util::stream::iter(ids)
        .map(|channel_id| {
            let client = client.clone();
            async move {
                match client.shows(&channel_id).await {
                    Ok(ShowsResult::Shows(shows)) => Some(shows),
                    Ok(ShowsResult::Error(_)) => {
                        tracing::debug!("No programme information available for a channel");
                        None
                    }
                    Err(_) => {
                        tracing::warn!("Failed to load programme information for a channel");
                        None
                    }
                }
            }
        })
        .buffered(MAX_PARALLEL_REQUESTS)
        .collect()
        .await
}

/// Do not present a programme that ended long ago as the current one.
fn remove_outdated_show(channel: &ChannelObject, now: i64) {
    if channel.end_time() > 0 && is_outdated(channel.end_time(), now) {
        channel.set_title(None::<String>);
        channel.set_subtitle(None::<String>);
        channel.set_description(None::<String>);
        channel.set_start_time(0);
        channel.set_end_time(0);
    }
}

fn apply_shows(channel: &ChannelObject, shows: Option<&[Show]>, now: i64) {
    let Some(show) = shows.and_then(|shows| current_show(shows, now)) else {
        remove_outdated_show(channel, now);
        return;
    };
    channel.set_title(Some(show.title.as_str()));
    channel.set_subtitle(show.subtitle.as_deref());
    channel.set_description(
        show.description
            .as_deref()
            .map(crate::programme_markup::markup)
            .as_deref(),
    );
    channel.set_start_time(show.start_time.unix_timestamp());
    channel.set_end_time(show.end_time.unix_timestamp());
}

mod imp {
    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(file = "src/live/view.blp")]
    pub struct TvLiveView {
        #[template_child]
        pub(super) stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub(super) search_entry: TemplateChild<gtk::SearchEntry>,
        #[template_child]
        pub(super) keyboard_prototype_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub(super) results_stack: TemplateChild<gtk::Stack>,
        #[template_child]
        pub(super) channels_list: TemplateChild<gtk::ListBox>,
        #[template_child]
        error_page: TemplateChild<adw::StatusPage>,

        filter: OnceCell<gtk::CustomFilter>,
        /// Incremented on every reload to discard outdated results.
        pub(super) generation: Cell<u64>,
        /// All loaded channels, regardless of the search.
        channels: RefCell<Option<gio::ListStore>>,
        retries: RefCell<ProgrammeRetries>,
        updating_programmes: Cell<bool>,
    }

    impl TvLiveView {
        async fn load_channels(&self) -> eyre::Result<gio::ListStore> {
            let client = TvApplication::get().zapp();
            let settings = TvSettings::get();
            let visible_channels = settings.live_channels();

            let live_channels = TvApplication::get()
                .live_channels()
                .await
                .map_err(|_| eyre::eyre!(gettext("Failed to load livestream channels")))?;

            let live_channels: Vec<(ChannelId, ChannelInfo)> = if visible_channels.is_empty() {
                live_channels
                    .iter()
                    .map(|(channel_id, channel_info)| (channel_id.clone(), channel_info.clone()))
                    .collect()
            } else {
                visible_channels
                    .into_iter()
                    .filter_map(|channel_id| {
                        let channel_info = live_channels.get(&channel_id)?;
                        Some((channel_id, channel_info.clone()))
                    })
                    .collect()
            };

            if live_channels.is_empty() {
                eyre::bail!(gettext("No livestream channels available"));
            }

            let channel_ids: Vec<ChannelId> =
                live_channels.iter().map(|(id, _)| id.clone()).collect();
            let shows = tokio(fetch_shows(client, channel_ids)).await;

            let now = unix_now();
            self.retries.take();
            let channel_objects = live_channels
                .into_iter()
                .zip(shows)
                .map(|((channel_id, channel_info), shows)| {
                    let channel = ChannelObject::new(
                        channel_id.as_ref(),
                        &channel_info.name,
                        &channel_info.stream_url,
                    );
                    apply_shows(&channel, shows.as_deref(), now);
                    self.record_request(&channel, shows.as_deref(), now);
                    channel
                })
                .collect::<gio::ListStore>();

            Ok(channel_objects)
        }

        fn record_request(&self, channel: &ChannelObject, shows: Option<&[Show]>, now: i64) {
            self.retries.borrow_mut().record(
                &channel.id(),
                channel.end_time(),
                shows.and_then(|shows| next_start(shows, now)),
                now,
                glib::random_int_range(5, 30).into(),
            );
        }

        /// Replaces programmes that have ended. Only the texts of the existing
        /// cards change, so the focus and an expanded card stay as they are.
        async fn update_programmes(&self) {
            if !self.obj().is_mapped() {
                return;
            }
            let now = unix_now();
            // Independent of running requests and of the time between them.
            for channel in self
                .channels
                .borrow()
                .iter()
                .flat_map(|channels| channels.iter::<ChannelObject>())
                .flatten()
            {
                remove_outdated_show(&channel, now);
            }
            if self.updating_programmes.get() {
                return;
            }
            let due: Vec<ChannelObject> = {
                let channels = self.channels.borrow();
                let retries = self.retries.borrow();
                channels
                    .iter()
                    .flat_map(|channels| channels.iter::<ChannelObject>())
                    .flatten()
                    .filter(|channel| retries.is_due(&channel.id(), channel.end_time(), now))
                    .collect()
            };
            if due.is_empty() {
                return;
            }
            self.updating_programmes.set(true);
            let generation = self.generation.get();
            let ids = due
                .iter()
                .map(|channel| ChannelId::from(channel.id()))
                .collect();
            let shows = tokio(fetch_shows(TvApplication::get().zapp(), ids)).await;
            self.updating_programmes.set(false);
            // a reload has replaced these channels in the meantime
            if self.generation.get() != generation {
                return;
            }
            let now = unix_now();
            for (channel, shows) in due.iter().zip(shows) {
                apply_shows(channel, shows.as_deref(), now);
                self.record_request(channel, shows.as_deref(), now);
            }
        }

        pub(super) async fn reload(&self) {
            let generation = self.generation.get() + 1;
            self.generation.set(generation);
            self.stack.set_visible_child_name("spinner");

            let result = self.load_channels().await;
            // a newer reload has started in the meantime
            if self.generation.get() != generation {
                return;
            }

            match result {
                Ok(channels) => {
                    self.channels.replace(Some(channels.clone()));
                    let channels =
                        gtk::FilterListModel::new(Some(channels), self.filter.get().cloned());
                    channels.connect_items_changed(glib::clone!(
                        #[weak(rename_to = slf)]
                        self,
                        move |channels, _, _, _| slf.show_results(channels.n_items())
                    ));
                    self.show_results(channels.n_items());

                    self.channels_list.bind_model(Some(&channels), |channel| {
                        glib::Object::builder::<TvLiveCard>()
                            .property("channel", channel)
                            .build()
                            .upcast()
                    });
                    self.stack.set_visible_child_name("channels");
                }
                Err(_) => {
                    // No upstream diagnostics in logs or UI: network errors may
                    // contain credential-bearing URLs or response data.
                    tracing::error!("Failed to load livestream channels");
                    self.error_page.set_description(Some(&gettext(
                        "Failed to load livestream channels. Check your connection and retry.",
                    )));
                    self.stack.set_visible_child_name("error");
                }
            }
        }

        /// Shows the list, or a hint if no channel matches the filter.
        fn show_results(&self, matches: u32) {
            let page = if matches == 0 && !self.search_entry.text().is_empty() {
                "no-matches"
            } else {
                "list"
            };
            self.results_stack.set_visible_child_name(page);
        }

        pub(super) fn focus_search(&self) {
            self.search_entry.grab_focus();
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TvLiveView {
        const NAME: &'static str = "TvLiveView";
        type Type = super::TvLiveView;
        type ParentType = adw::Bin;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for TvLiveView {
        fn constructed(&self) {
            self.parent_constructed();

            let settings = TvSettings::get();

            self.filter
                .set(channel_filter(&self.search_entry))
                .expect("the view is constructed once");
            // typing anywhere in the view filters the channels
            self.search_entry.set_key_capture_widget(Some(&*self.obj()));

            let search = self.search_entry.get();
            crate::keyboard::bind_launcher(
                &self.keyboard_prototype_button,
                &search,
                crate::keyboard::KeyboardOptions::default(),
            );

            // A second activation of an expanded row plays it. Keep playback
            // in the existing card action, which the explicit button also uses.
            connect_live_row_activation(&self.channels_list, |row| {
                if let Err(error) = row.activate_action("card.play", None) {
                    tracing::warn!("Failed to activate livestream playback: {error}");
                }
            });

            let slf = self.to_owned();
            spawn(async move { slf.reload().await });

            settings.connect_live_channels_changed(glib::clone!(
                #[weak(rename_to = slf)]
                self,
                move |_| {
                    spawn(async move { slf.reload().await });
                }
            ));

            // Programmes may have ended while the view was hidden.
            self.obj().connect_map(|view| {
                let slf = view.imp().to_owned();
                spawn(async move { slf.update_programmes().await });
            });
            glib::timeout_add_local(
                Duration::from_secs(PROGRAMME_CHECK_SECONDS),
                glib::clone!(
                    #[weak(rename_to = slf)]
                    self,
                    #[upgrade_or]
                    glib::ControlFlow::Break,
                    move || {
                        spawn(async move { slf.update_programmes().await });
                        glib::ControlFlow::Continue
                    }
                ),
            );
        }
    }
    impl WidgetImpl for TvLiveView {}
    impl BinImpl for TvLiveView {}
}

glib::wrapper! {
    pub struct TvLiveView(ObjectSubclass<imp::TvLiveView>)
        @extends gtk::Widget, adw::Bin,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl TvLiveView {
    /// Reloads the channel list and the programme, e.g. after an error.
    pub fn reload(&self) {
        TvApplication::get().live_channels().load();
        let slf = self.imp().to_owned();
        spawn(async move { slf.reload().await });
    }

    pub fn focus_search(&self) {
        self.imp().focus_search();
    }

    /// Expose the real channel toolbar for offline mapped GTK navigation tests.
    /// Production still waits for the normal asynchronous channel load.
    #[cfg(test)]
    pub(crate) fn show_toolbar_for_test(&self) {
        self.imp().stack.set_visible_child_name("channels");
    }

    /// Hold the real spinner visible for native boundary testing even when
    /// the host's asynchronous channel feed returns immediately. Invalidating
    /// the pending load prevents a background completion from changing the
    /// page while a physical D-pad assertion is being measured.
    #[cfg(test)]
    pub(crate) fn show_spinner_for_test(&self) {
        let imp = self.imp();
        imp.generation.set(imp.generation.get().saturating_add(1));
        imp.stack.set_visible_child_name("spinner");
    }

    /// Exercise the real channel-list-to-toolbar Up boundary without network
    /// requests. A synthetic row is only inserted when the offline fixture
    /// has not loaded a channel model.
    #[cfg(test)]
    pub(crate) fn focus_first_channel_for_test(&self) -> bool {
        let imp = self.imp();
        imp.results_stack.set_visible_child_name("list");
        if imp.channels_list.row_at_index(0).is_none() {
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&gtk::Label::new(Some("Synthetic channel"))));
            imp.channels_list.append(&row);
        }
        imp.channels_list
            .row_at_index(0)
            .is_some_and(|row| row.grab_focus())
    }

    /// Test-only complete native Live rows backed by actual TvLiveCard and
    /// ChannelObject widgets. No network requests or player activation.
    #[cfg(test)]
    pub(crate) fn install_native_channel_rows(&self) {
        let imp = self.imp();
        // Invalidate a pending async production load before installing this
        // disposable model so its completion cannot rebind the test rows.
        imp.generation.set(imp.generation.get().saturating_add(1));
        let model = (0..5)
            .map(|index| {
                ChannelObject::new(
                    &format!("focus-navigation-live-{index}"),
                    &format!("Fixture Live {index}"),
                    "https://example.invalid/offline",
                )
            })
            .collect::<gio::ListStore>();
        imp.channels_list.bind_model(Some(&model), |channel| {
            glib::Object::builder::<TvLiveCard>()
                .property("channel", channel)
                .build()
                .upcast()
        });
        imp.results_stack.set_visible_child_name("list");
        imp.stack.set_visible_child_name("channels");
    }

    #[cfg(test)]
    pub(crate) fn native_channel_id(&self, index: i32) -> Option<String> {
        self.imp()
            .channels_list
            .row_at_index(index)?
            .downcast::<TvLiveCard>()
            .ok()?
            .channel()
            .map(|channel| channel.id())
    }

    /// Collapse a disposable native Live row between independent LIVE_PLAY_IDENTITY portals.
    /// This only prepares the next physical D-pad route and never plays media.
    #[cfg(test)]
    pub(crate) fn focus_navigation_collapse_test_channel(&self, index: i32) {
        self.imp()
            .channels_list
            .row_at_index(index)
            .expect("focus_navigation real Live row")
            .downcast::<TvLiveCard>()
            .expect("focus_navigation real Live card")
            .set_expanded(false);
    }

    /// The Live focus style must reach the button actually selected by the
    /// remote, even when programmatic focus is not yet :focus-visible.
    #[cfg(test)]
    pub(crate) fn assert_keyboard_remote_focus_styled(&self) {
        let button = &self.imp().keyboard_prototype_button;
        assert!(
            button.has_focus(),
            "Up from first channel must focus Keyboard"
        );
        let toolbar = button.parent().expect("Live keyboard toolbar");
        assert!(
            toolbar.has_css_class("tv-live-controls"),
            "Live keyboard must be inside a visible remote-focus styling scope"
        );
        assert!(
            self.imp().search_entry.is_ancestor(&toolbar),
            "Live search and Keyboard must share focus styling"
        );
        let css = gio::resources_lookup_data(
            "/io/github/Certain1989/Broadcaster/broadcaster.css",
            gio::ResourceLookupFlags::NONE,
        )
        .expect("bundled application focus stylesheet");
        let css = String::from_utf8_lossy(css.as_ref());
        for selector in [
            ".tv-live-controls button:focus",
            ".tv-live-controls button:focus-within",
            ".tv-live-controls button:focus-visible",
        ] {
            assert!(
                css.contains(selector),
                "focused Keyboard needs bundled stylesheet selector {selector}"
            );
        }
    }

    /// D-pad Left and remote Back from the real Play control return to its
    /// owning row, without activating playback or changing the selected page.
    /// A rebound model cannot reuse the stale row: ownership is resolved
    /// exclusively from the current focused widget's actual GTK ancestry.
    pub fn focus_play_return(&self, focused: &gtk::Widget) -> bool {
        if !focused.is_ancestor(self.upcast_ref::<gtk::Widget>()) {
            return false;
        }
        let mut ancestor = focused.parent();
        while let Some(widget) = ancestor {
            if let Some(row) = widget.downcast_ref::<TvLiveCard>() {
                return live_play_button(row.upcast_ref())
                    .is_some_and(|button| focused == button.upcast_ref::<gtk::Widget>())
                    && row.grab_focus();
            }
            ancestor = widget.parent();
        }
        false
    }

    /// Only mapped upper controls belong to spatial arrow navigation.
    /// Returning the actual field instance preserves K1's ON/OFF launcher.
    pub fn toolbar_focus_targets(&self) -> Vec<gtk::Widget> {
        let imp = self.imp();
        vec![
            imp.search_entry.get().upcast(),
            imp.keyboard_prototype_button.get().upcast(),
        ]
    }

    pub fn focus_keyboard_prototype(&self) -> bool {
        self.imp().keyboard_prototype_button.grab_focus()
    }

    pub fn keyboard_prototype_has_focus(&self, widget: &gtk::Widget) -> bool {
        widget
            == self
                .imp()
                .keyboard_prototype_button
                .upcast_ref::<gtk::Widget>()
    }
}

/// Locate the actual Play control without exposing the card template's
/// private implementation or guessing an action from child order.
fn live_play_button(widget: &gtk::Widget) -> Option<gtk::Button> {
    if let Some(button) = widget.downcast_ref::<gtk::Button>() {
        if button.action_name().as_deref() == Some("card.play") {
            return Some(button.clone());
        }
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(button) = live_play_button(&current) {
            return Some(button);
        }
        child = current.next_sibling();
    }
    None
}

/// Connect GTK's normal row-activation signal (keyboard/remote OK or mouse)
/// without intercepting Return globally or interfering with child buttons.
fn connect_live_row_activation(list: &gtk::ListBox, play: impl Fn(&TvLiveCard) + 'static) {
    list.connect_row_activated(move |_, row| {
        let row = row
            .downcast_ref::<TvLiveCard>()
            .expect("invalid livestream ListBoxRow type");
        if row.expanded() {
            play(row);
        } else {
            row.set_expanded(true);
            // Remote OK enters the primary action without starting playback.
            // It is a real button rather than a synthetic card focus target.
            if let Some(button) = live_play_button(row.upcast_ref()) {
                button.grab_focus();
            }
        }
    });
}

#[cfg(test)]
mod live_row_activation_tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    /// Exercises the actual GTK ListBox signal and the same signal handler used
    /// in production. Playback is replaced by a counter so mpv is never started.
    #[test]
    #[ignore = "requires a live GDK display; CI executes this under xvfb-run"]
    fn gtk_row_activation_expands_then_plays_exactly_once() {
        let bytes = glib::Bytes::from_static(crate::GRESOURCE_BYTES);
        let resource = gio::Resource::from_data(&bytes).expect("valid bundled resources");
        gio::resources_register(&resource);
        gtk::init().expect("GTK needs a test display");

        // No current-show metadata: these channels must still be playable.
        let channel = ChannelObject::new("test", "Test channel", "https://example.org/live");
        let card: TvLiveCard = glib::Object::builder()
            .property("channel", &channel)
            .build();
        let list = gtk::ListBox::new();
        list.append(&card);

        let starts = Rc::new(Cell::new(0u32));
        connect_live_row_activation(&list, {
            let starts = starts.clone();
            move |_| starts.set(starts.get() + 1)
        });

        assert!(!card.expanded());
        list.emit_by_name::<()>("row-activated", &[&card]);
        assert!(card.expanded());
        assert_eq!(starts.get(), 0);

        list.emit_by_name::<()>("row-activated", &[&card]);
        assert!(card.expanded());
        assert_eq!(starts.get(), 1);

        // One activation causes one playback request; the existing play
        // button still binds directly to the same card.play class action.
        assert!(has_play_button(card.upcast_ref()));
        card.set_expanded(false);
        list.emit_by_name::<()>("row-activated", &[&card]);
        assert!(card.expanded());
        assert_eq!(starts.get(), 1);
    }

    fn has_play_button(widget: &gtk::Widget) -> bool {
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if button.action_name().as_deref() == Some("card.play") {
                return true;
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if has_play_button(&current) {
                return true;
            }
            child = current.next_sibling();
        }
        false
    }
}

#[cfg(test)]
mod programme_description_markup_tests {
    #[test]
    fn default_sanitizer_preserves_formatting_without_css_or_svg_animation() {
        // The crate::programme_markup::markup path uses ammonia's default allowlist.
        // The style/SVG conditions described in RUSTSEC-2021-0157/0158
        // must not be enabled when displaying programme descriptions.
        let input = r#"<b>Bold programme</b><span style="color:red">Text</span><svg><a><animateMotion attributeName="href" to="javascript:alert(1)"></animateMotion></a></svg>"#;
        let rendered = crate::programme_markup::markup(input);

        assert!(rendered.contains("<b>Bold programme</b>"));
        assert!(!rendered.contains("style="));
        assert!(!rendered.contains("javascript:"));
        assert!(!rendered.contains("animateMotion"));
    }
}

#[cfg(test)]
mod programme_update_tests {
    use super::*;

    fn show(title: &str, start: i64, end: i64) -> Show {
        Show {
            title: title.into(),
            subtitle: None,
            description: None,
            channel: ChannelId::from("a".to_owned()),
            start_time: time::OffsetDateTime::from_unix_timestamp(start).unwrap(),
            end_time: time::OffsetDateTime::from_unix_timestamp(end).unwrap(),
        }
    }

    #[test]
    fn an_ended_programme_is_replaced_by_the_one_on_air() {
        let channel = ChannelObject::new("a", "A", "https://example.invalid/a");
        let shows = [show("First", 1000, 2000), show("Second", 2000, 3000)];
        apply_shows(&channel, Some(&shows), 1500);
        assert_eq!(channel.title().as_deref(), Some("First"));
        apply_shows(&channel, Some(&shows), 2000);
        assert_eq!(channel.title().as_deref(), Some("Second"));
        assert_eq!((channel.start_time(), channel.end_time()), (2000, 3000));

        // A failing request keeps the last programme only for a short time.
        apply_shows(&channel, None, 3000 + ENDED_PROGRAMME_GRACE_SECONDS - 1);
        assert_eq!(channel.title().as_deref(), Some("Second"));
        apply_shows(&channel, None, 3000 + ENDED_PROGRAMME_GRACE_SECONDS);
        assert_eq!(channel.title(), None);
        assert_eq!(channel.end_time(), 0);
    }

    #[test]
    fn a_gap_shows_no_programme_and_ends_with_the_next_one() {
        let channel = ChannelObject::new("a", "A", "https://example.invalid/a");
        let shows = [show("Later", 3000, 4000), show("Next", 2000, 3000)];
        apply_shows(&channel, Some(&shows), 1500);
        assert_eq!((channel.title(), channel.end_time()), (None, 0));
        assert_eq!(next_start(&shows, 1500), Some(2000));

        // The start of the next programme comes before a long backoff.
        let mut retries = ProgrammeRetries::default();
        for _ in 0..7 {
            retries.record("a", 0, None, 1500, 0);
        }
        assert!(!retries.is_due("a", 0, 5000));
        retries.record("a", 0, next_start(&shows, 1500), 1500, 5);
        assert!(!retries.is_due("a", 0, 2004));
        assert!(retries.is_due("a", 0, 2005));
        // Without a known start the normal backoff applies.
        let mut retries = ProgrammeRetries::default();
        retries.record("a", 0, Some(9000), 1500, 0);
        assert!(retries.is_due("a", 0, 1560));
    }

    #[test]
    fn the_order_of_the_programmes_does_not_matter() {
        let shows = [
            show("Long ago", 0, 1000),
            show("Ended last", 1500, 2000),
            show("Ended before", 1000, 1500),
            show("Later", 2500, 3000),
        ];
        assert_eq!(current_show(&shows, 2100).unwrap().title, "Ended last");
        assert_eq!(current_show(&shows, 2500).unwrap().title, "Later");
        // The special broadcast interrupts the longer one.
        let shows = [show("Special", 1200, 1300), show("Long", 1000, 2000)];
        assert_eq!(current_show(&shows, 1250).unwrap().title, "Special");
        assert_eq!(current_show(&shows, 1300).unwrap().title, "Long");
    }

    #[test]
    fn an_ended_programme_disappears_without_an_answer() {
        let channel = ChannelObject::new("a", "A", "https://example.invalid/a");
        apply_shows(&channel, Some(&[show("Ended", 1000, 2000)]), 1500);
        remove_outdated_show(&channel, 2000 + ENDED_PROGRAMME_GRACE_SECONDS - 1);
        assert_eq!(channel.title().as_deref(), Some("Ended"));
        remove_outdated_show(&channel, 2000 + ENDED_PROGRAMME_GRACE_SECONDS);
        assert_eq!((channel.title(), channel.end_time()), (None, 0));
    }

    #[test]
    fn a_channel_is_asked_again_when_its_programme_ends_and_then_backs_off() {
        let mut retries = ProgrammeRetries::default();
        retries.record("a", 2000, None, 1000, 10);
        assert!(!retries.is_due("a", 2000, 1999));
        assert!(!retries.is_due("a", 2000, 2009));
        assert!(retries.is_due("a", 2000, 2010));

        // Upstream still returns the ended programme.
        let mut now = 2010;
        let mut delays = Vec::new();
        for _ in 0..9 {
            retries.record("a", 2000, None, now, 0);
            let next = (now..).find(|&at| retries.is_due("a", 2000, at)).unwrap();
            delays.push(next - now);
            now = next;
        }
        assert_eq!(delays, [60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]);

        // A new programme ends the backoff.
        retries.record("a", now + 500, None, now, 0);
        retries.record("a", now + 500, None, now + 500, 0);
        assert!(retries.is_due("a", now + 500, now + 560));
    }
}
