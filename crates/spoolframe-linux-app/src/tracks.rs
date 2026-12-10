//! The player's audio, subtitle and quality menu, and how the item's
//! tracks map onto the streams that play. The menu is built from what the
//! backend tells ([`MediaInfo`]) and picks through [`Picker`]: how an
//! engine selects its own streams is the backend's.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use std::rc::Weak;

use gtk::prelude::*;
use spoolframe_linux_core::format;
use spoolframe_protocol::{PlaybackPlan, SubtitleAction, SubtitleDelivery};
use spoolframe_types::MediaTracks;

use crate::playback_backend::{BackendError, MediaInfo, TrackId};

/// The item's subtitle track each of the player's subtitle `streams` is,
/// in their order, as `plan` sends them; `None` for a stream that is none
/// of them. A direct play's file holds the item's embedded tracks in
/// their order, and the external file, whose stream is `external`, is
/// the plan's subtitle. A converted output holds one subtitle stream, the
/// one it was planned with, unless it is burned in or read as a file.
pub fn stream_tracks(
    tracks: &MediaTracks,
    plan: &PlaybackPlan,
    streams: &[String],
    external: Option<&str>,
) -> Vec<Option<u32>> {
    let (planned, mut own): (Option<u32>, Box<dyn Iterator<Item = u32>>) = match plan {
        PlaybackPlan::Direct { subtitle, .. } => (
            subtitle
                .filter(|s| s.delivery == SubtitleDelivery::External)
                .map(|s| s.index),
            Box::new(
                (0..tracks.subtitles.len() as u32)
                    .filter(|&n| !tracks.subtitles[n as usize].external),
            ),
        ),
        PlaybackPlan::Converted {
            subtitle: Some(subtitle),
            ..
        } => match subtitle.action {
            SubtitleAction::Copy { .. } | SubtitleAction::Convert { .. } => {
                (None, Box::new(std::iter::once(subtitle.index)))
            }
            SubtitleAction::Ocr { .. } => (Some(subtitle.index), Box::new(std::iter::empty())),
            SubtitleAction::BurnIn { .. } | SubtitleAction::Unknown => {
                (None, Box::new(std::iter::empty()))
            }
            // An action from a later server: no stream of the output is
            // taken for the subtitle, as for an unknown one.
            other => {
                tracing::debug!(action = ?other, "a subtitle action this build does not know");
                (None, Box::new(std::iter::empty()))
            }
        },
        _ => (None, Box::new(std::iter::empty())),
    };
    streams
        .iter()
        .map(|id| match Some(id.as_str()) == external {
            true => planned,
            false => own.next(),
        })
        .collect()
}

/// The item's audio track each of the player's `streams` audio streams
/// is, in their order, as `plan` sends them: a direct play's file holds
/// the item's tracks in their order; a converted output holds the one it
/// was planned with (as the SDK's `map_selection` picks them).
pub fn audio_stream_tracks(
    tracks: &MediaTracks,
    plan: &PlaybackPlan,
    streams: usize,
) -> Vec<Option<u32>> {
    (0..streams)
        .map(|n| match plan {
            PlaybackPlan::Direct { .. } => (n < tracks.audio.len()).then_some(n as u32),
            PlaybackPlan::Converted {
                audio: Some(audio), ..
            } if n == 0 => Some(audio.index),
            _ => None,
        })
        .collect()
}

/// How a pick of one of the item's audio tracks is carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPick {
    /// It plays already: nothing changes, nothing is kept.
    Playing,
    /// A direct play's file has it: the engine switches to this stream.
    Stream(usize),
    /// A conversion carries one track: the server plans it again
    /// (`change_audio`). Never for a direct play, which a re-plan can
    /// turn into a conversion.
    Replan,
    /// A direct play whose file lacks it: the playback starts again
    /// with it.
    Restart,
}

/// How to play the item's audio track `track`: `streams` is what each
/// audio stream is ([`audio_stream_tracks`]), `playing` the stream that
/// plays, `direct` whether the plan is a direct play.
pub fn audio_pick(
    streams: &[Option<u32>],
    playing: Option<usize>,
    direct: bool,
    track: u32,
) -> AudioPick {
    if playing.and_then(|p| streams.get(p).copied().flatten()) == Some(track) {
        return AudioPick::Playing;
    }
    match (direct, streams.iter().position(|s| *s == Some(track))) {
        (true, Some(stream)) => AudioPick::Stream(stream),
        (true, None) => AudioPick::Restart,
        (false, _) => AudioPick::Replan,
    }
}

/// The item's audio tracks, where the server lists them: the menu offers
/// every one, not only the streams that play, and a pick goes to the
/// playback, which decides how it is carried out ([`audio_pick`]).
pub struct ServerAudio {
    /// Each track's place in the item's audio tracks, and its name.
    pub tracks: Vec<(u32, String)>,
    /// The track playing now, for the menu's mark.
    pub playing: Rc<dyn Fn() -> Option<u32>>,
    pub pick: Rc<dyn Fn(u32)>,
}

/// Subtitle lists longer than this get a search field.
pub const SEARCH_FROM: usize = 3;

/// The menu's width: its rows wrap within it.
const MENU_WIDTH: i32 = 320;

/// The player's audio and subtitle menu: lists to pick one from, with a
/// check mark on what plays. `subtitles_on` is shared with the player,
/// which also turns subtitles on and off (the item page's choice, an
/// external subtitle); an engine need not say whether they are on.
/// It holds its picker weakly: a menu outliving its playback must not
/// hold the last reference to it, nor to the engine under it.
/// The quality section (P6-06): what is chosen now, with the height the
/// server encodes to, and how to choose.
/// Opens Search for subtitles over the widget the menu hangs from.
pub type FindSubtitles = Rc<dyn Fn(&gtk::Widget)>;

/// What the subtitle section offers past the file's own streams, where
/// the server has it.
#[derive(Default)]
pub struct SubtitleExtras {
    /// Search for subtitles… (PX-02), under the subtitles, as the board
    /// LinuxPlayer has it; it opens over what the menu hangs from.
    pub find: Option<FindSubtitles>,
    /// The chosen external text subtitle's timing (PX-03), under it.
    pub timing: Option<crate::subtitle_timing::TimingMenu>,
    /// The server's tracks the stream has none of, after its own.
    pub elsewhere: Option<ServerSubtitles>,
    /// The item's track each subtitle stream of the menu's media info is,
    /// with the server's name for it, where known ([`stream_tracks`]); a
    /// stream without one is named by its language and format.
    pub streams: Vec<Option<(u32, String)>>,
    /// Told the item's subtitle track a pick from the menu shows: `None`
    /// for Off, or a stream that is no track of the item.
    pub picked: Option<Rc<dyn Fn(Option<u32>)>>,
}

/// The item's subtitle tracks that only the server has for this playback:
/// a downloaded one, or one a conversion did not carry. Picking one starts
/// the item again with it, as Search for subtitles does.
pub struct ServerSubtitles {
    /// Each track's place in the item's subtitles, and its name.
    pub tracks: Vec<(u32, String)>,
    pub pick: Rc<dyn Fn(u32)>,
}

/// What the menu picks through, the playback: by place in the list the
/// menu was built from, which the backend resolves against what it plays
/// now (see [`crate::playback_backend::resolve_track`]).
pub trait Picker {
    fn select_audio(&self, from: &MediaInfo, position: usize) -> Result<(), BackendError>;
    fn select_subtitle(
        &self,
        from: &MediaInfo,
        position: Option<usize>,
    ) -> Result<(), BackendError>;
    fn current_audio(&self) -> Option<TrackId>;
    fn current_subtitle(&self) -> Option<TrackId>;
}

pub struct QualityMenu {
    pub current: Rc<dyn Fn() -> (spoolframe_client_sdk::PlaybackQuality, Option<u32>)>,
    pub choose: Rc<dyn Fn(spoolframe_client_sdk::PlaybackQuality)>,
}

pub fn menu(
    picker: Weak<dyn Picker>,
    info: &MediaInfo,
    subtitles_on: &Rc<Cell<bool>>,
    failed: Rc<dyn Fn(&str)>,
    quality: Option<QualityMenu>,
    server_audio: Option<ServerAudio>,
    SubtitleExtras {
        find,
        timing,
        elsewhere,
        streams: stream_names,
        picked,
    }: SubtitleExtras,
) -> gtk::Popover {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(8)
        .margin_end(8)
        .width_request(MENU_WIDTH)
        .build();

    // The server's tracks where it lists them; else (a download) the
    // file's streams.
    let audio_names: Vec<String> = match &server_audio {
        Some(server) => server.tracks.iter().map(|(_, name)| name.clone()).collect(),
        None => info
            .audio
            .iter()
            .map(|s| {
                stream_label(
                    s.language.as_deref(),
                    s.codec.as_deref(),
                    s.channels.map(format::channels),
                )
            })
            .collect(),
    };
    let server_audio = server_audio.map(Rc::new);
    let audio = PickList::new(&audio_names);
    column.append(&heading("Audio"));
    column.append(&audio.list);

    // Off, the streams, then the server's tracks the streams lack.
    let streams = info.subtitles.len();
    let subtitle_names: Vec<String> = std::iter::once("Off".to_owned())
        .chain(
            // The server's name where the stream is one of its tracks: a
            // subtitle file has no language tag, and its format alone
            // ("SubRip") said nothing of which it was.
            info.subtitles
                .iter()
                .enumerate()
                .map(|(n, s)| match stream_names.get(n) {
                    Some(Some((_, name))) => name.clone(),
                    _ => stream_label(s.language.as_deref(), s.codec.as_deref(), None),
                }),
        )
        .chain(
            elsewhere
                .iter()
                .flat_map(|e| e.tracks.iter().map(|(_, name)| name.clone())),
        )
        .collect();
    let subtitles = PickList::new(&subtitle_names);
    let subtitles_heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = heading("Subtitles");
    title.set_hexpand(true);
    subtitles_heading.append(&title);
    column.append(&subtitles_heading);
    if subtitle_names.len() > SEARCH_FROM {
        // As designed: how many tracks match, beside the heading.
        let total = subtitle_names.len() - 1;
        let count = gtk::Label::builder()
            .label(count_label(total, total))
            .css_classes(["dim-label", "caption"])
            .build();
        subtitles_heading.append(&count);
        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search subtitles")
            .css_classes(["track-search"])
            .build();
        let names = Rc::new(subtitle_names.clone());
        let query = Rc::new(RefCell::new(String::new()));
        {
            let (names, query) = (names.clone(), query.clone());
            subtitles.list.set_filter_func(move |row| {
                let index = row.index() as usize;
                // "Off" always stays.
                index == 0 || matches(&names[index], &query.borrow())
            });
        }
        let list = subtitles.list.clone();
        search.connect_search_changed(move |entry| {
            let text = entry.text().to_string();
            // "Off" is not a track.
            let shown = names[1..].iter().filter(|n| matches(n, &text)).count();
            count.set_label(&count_label(shown, total));
            query.replace(text);
            list.invalidate_filter();
        });
        column.append(&search);
    }
    let scroller = gtk::ScrolledWindow::builder()
        .child(&subtitles.list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(320)
        .propagate_natural_height(true)
        .build();
    column.append(&scroller);
    let find_button = find.map(|find| {
        let button = gtk::Button::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name(crate::icons::SEARCH)
                    .label("Search for subtitles…")
                    .halign(gtk::Align::Start)
                    .build(),
            )
            .css_classes(["flat", "subtitle-find"])
            .build();
        column.append(&button);
        (button, find)
    });
    let timing = timing.map(|menu| {
        let (section, draw) = crate::subtitle_timing::section(menu);
        column.append(&section);
        draw
    });

    {
        let (picker, info, marks, failed, server) = (
            picker.clone(),
            info.clone(),
            audio.clone(),
            failed.clone(),
            server_audio.clone(),
        );
        audio.list.connect_row_activated(move |_, row| {
            let position = row.index() as usize;
            if let Some(server) = &server {
                if let Some(&(track, _)) = server.tracks.get(position) {
                    marks.mark(Some(position));
                    (server.pick)(track);
                }
                return;
            }
            let Some(picker) = picker.upgrade() else {
                return;
            };
            match picker.select_audio(&info, position) {
                Ok(()) => marks.mark(Some(position)),
                Err(e) => {
                    tracing::warn!(error = %e, position, "cannot switch audio");
                    failed(crate::playback::AUDIO_FAILED);
                }
            }
        });
    }
    {
        let (picker, info, marks, on, failed) = (
            picker.clone(),
            info.clone(),
            subtitles.clone(),
            subtitles_on.clone(),
            failed.clone(),
        );
        subtitles.list.connect_row_activated(move |list, row| {
            let Some(picker) = picker.upgrade() else {
                return;
            };
            // Row 0 is "Off"; the streams follow, then the server's tracks.
            let position = (row.index() as usize).checked_sub(1);
            if let Some(elsewhere) = &elsewhere
                && let Some(&(track, _)) = position
                    .and_then(|p| p.checked_sub(streams))
                    .and_then(|n| elsewhere.tracks.get(n))
            {
                marks.mark(Some(row.index() as usize));
                // The item starts again, with a new menu.
                if let Some(popover) = list.ancestor(gtk::Popover::static_type()) {
                    popover.downcast_ref::<gtk::Popover>().unwrap().popdown();
                }
                (elsewhere.pick)(track);
                return;
            }
            match picker.select_subtitle(&info, position) {
                Ok(()) => {
                    on.set(position.is_some());
                    marks.mark(Some(row.index() as usize));
                    if let Some(picked) = &picked {
                        picked(
                            position.and_then(|p| {
                                stream_names.get(p).cloned().flatten().map(|(n, _)| n)
                            }),
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, ?position, "cannot switch subtitles");
                    failed(crate::playback::SUBTITLES_FAILED);
                }
            }
        });
    }

    // Below Subtitles, as sf-design placed it: Auto, the bitrates, and
    // Original. Choosing plans the playback again.
    let quality = quality.map(|menu| {
        let choices = spoolframe_client_sdk::PlaybackQuality::choices();
        let names: Vec<String> = choices
            .iter()
            .map(|q| crate::quality::label(*q, None))
            .collect();
        let picks = PickList::new(&names);
        column.append(&heading("Quality"));
        column.append(&picks.list);
        let (marks, choose) = (picks.clone(), menu.choose.clone());
        picks.list.connect_row_activated(move |_, row| {
            let index = row.index() as usize;
            if let Some(quality) = choices.get(index) {
                marks.mark(Some(index));
                choose(*quality);
            }
        });
        (picks, menu.current)
    });

    // One width whatever it holds, its end at the button's: centred on
    // the button, it was as wide as its widest row (Timing shown or not,
    // the server's track names), and moved sideways between openings.
    let clamp = adw::Clamp::builder()
        .maximum_size(MENU_WIDTH)
        .tightening_threshold(MENU_WIDTH)
        .child(&column)
        .build();
    let popover = gtk::Popover::builder()
        .child(&clamp)
        .halign(gtk::Align::End)
        .build();
    if let Some((button, find)) = find_button {
        let popover = popover.downgrade();
        button.connect_clicked(move |_| {
            let Some(popover) = popover.upgrade() else {
                return;
            };
            popover.popdown();
            if let Some(anchor) = popover.parent() {
                find(&anchor);
            }
        });
    }
    // What plays can change without the menu (the item page's choice, an
    // external subtitle arriving), so the marks are read on each opening.
    let (info, on) = (info.clone(), subtitles_on.clone());
    popover.connect_show(move |_| {
        let Some(picker) = picker.upgrade() else {
            return;
        };
        audio.mark(match &server_audio {
            Some(server) => (server.playing)()
                .and_then(|track| server.tracks.iter().position(|(t, _)| *t == track)),
            None => picker
                .current_audio()
                .and_then(|id| info.audio_position(&id)),
        });
        let subtitle = match on.get() {
            false => Some(0),
            true => picker
                .current_subtitle()
                .and_then(|id| info.subtitle_position(&id))
                .map(|p| p + 1),
        };
        subtitles.mark(subtitle);
        if let Some(draw) = &timing {
            draw();
        }
        if let Some((picks, current)) = &quality {
            let (chosen, height) = current();
            picks.rename(
                0,
                &crate::quality::label(spoolframe_client_sdk::PlaybackQuality::Auto, height),
            );
            picks.mark(Some(chosen.choice_index()));
        }
    });
    popover
}

/// Whether a track's label matches what was typed: every word, anywhere,
/// ignoring case.
pub fn matches(label: &str, query: &str) -> bool {
    let label = label.to_lowercase();
    query
        .split_whitespace()
        .all(|word| label.contains(&word.to_lowercase()))
}

/// A list where activating a row picks it; the picked row has a check
/// mark. Nothing can be unpicked, only another row picked.
#[derive(Clone)]
struct PickList {
    list: gtk::ListBox,
    checks: Rc<Vec<gtk::Image>>,
    names: Rc<Vec<gtk::Label>>,
}

impl PickList {
    fn new(names: &[String]) -> Self {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(true)
            .css_classes(["pick-list"])
            .build();
        let mut checks = Vec::new();
        let mut labels = Vec::new();
        for name in names {
            let check = gtk::Image::builder()
                .icon_name(crate::icons::CHECK)
                .opacity(0.0)
                .build();
            let row = gtk::Box::builder()
                .spacing(10)
                .margin_top(8)
                .margin_bottom(8)
                .margin_start(10)
                .margin_end(10)
                .build();
            // As designed: the name, and the check at the right.
            let label = gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            row.append(&label);
            labels.push(label);
            check.add_css_class("accent");
            row.append(&check);
            list.append(&row);
            checks.push(check);
        }
        Self {
            list,
            checks: Rc::new(checks),
            names: Rc::new(labels),
        }
    }

    /// Names row `index` anew.
    fn rename(&self, index: usize, name: &str) {
        if let Some(label) = self.names.get(index) {
            label.set_label(name);
        }
    }

    /// Checks and fills the picked row.
    fn mark(&self, picked: Option<usize>) {
        for (i, check) in self.checks.iter().enumerate() {
            let on = Some(i) == picked;
            check.set_opacity(if on { 1.0 } else { 0.0 });
            if let Some(row) = self.list.row_at_index(i as i32) {
                if on {
                    row.add_css_class("picked");
                } else {
                    row.remove_css_class("picked");
                }
            }
        }
    }
}

fn heading(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text.to_uppercase())
        .xalign(0.0)
        .margin_top(6)
        .css_classes(["caption-heading", "dim-label"])
        .build()
}

/// "3 of 41": the subtitle tracks a search shows, of all of them.
pub fn count_label(shown: usize, total: usize) -> String {
    format!("{shown} of {total}")
}

/// A stream's name in the menu: language, codec and channels, whichever
/// the file says.
pub fn stream_label(language: Option<&str>, codec: Option<&str>, extra: Option<String>) -> String {
    let parts: Vec<String> = [language.map(str::to_owned), codec.map(str::to_owned), extra]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        "Unnamed track".to_owned()
    } else {
        parts.join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_matches_every_word_in_any_case() {
        assert!(matches("English · SDH · SubRip", "sdh english"));
    }

    #[test]
    fn a_search_with_a_missing_word_does_not_match() {
        assert!(!matches("English · SubRip", "english sdh"));
    }

    #[test]
    fn the_count_says_how_many_tracks_a_search_shows() {
        assert_eq!(count_label(3, 41), "3 of 41");
    }

    /// An item's subtitles, each embedded or external.
    fn item_subtitles(external: &[bool]) -> MediaTracks {
        MediaTracks {
            subtitles: external
                .iter()
                .map(|&external| spoolframe_types::SubtitleTrack {
                    language: Some("eng".into()),
                    title: None,
                    forced: false,
                    default: false,
                    external,
                    role: spoolframe_types::SubtitleRole::default(),
                    timing: None,
                    download: None,
                })
                .collect(),
            ..MediaTracks::default()
        }
    }

    fn direct(subtitle: Option<(u32, SubtitleDelivery)>) -> PlaybackPlan {
        PlaybackPlan::Direct {
            container: spoolframe_types::Container::Matroska,
            video: None,
            audio: None,
            subtitle: subtitle.map(|(index, delivery)| spoolframe_protocol::PlannedSubtitle {
                index,
                format: spoolframe_types::SubtitleFormat::Srt,
                delivery,
            }),
            source_codec: None,
        }
    }

    fn converted(index: u32, action: SubtitleAction) -> PlaybackPlan {
        PlaybackPlan::Converted {
            delivery: spoolframe_types::Delivery::Progressive,
            container: spoolframe_types::Container::Matroska,
            video: None,
            audio: None,
            subtitle: Some(spoolframe_protocol::ConvertedSubtitle { index, action }),
            reasons: Vec::new(),
            ladder: Vec::new(),
            source_codec: None,
        }
    }

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// Banshee S3E9: a searched subtitle (the item's third track, after
    /// two embedded ones) joined the engine's streams between the embedded
    /// ones. It is the plan's track wherever it lands, and the embedded
    /// streams keep their order around it.
    #[test]
    fn a_direct_plays_file_and_its_subtitle_file_are_the_items_tracks() {
        let tracks = item_subtitles(&[false, false, true]);
        let plan = direct(Some((2, SubtitleDelivery::External)));
        assert_eq!(
            stream_tracks(&tracks, &plan, &ids(&["e0", "file", "e1"]), Some("file")),
            [Some(0), Some(2), Some(1)]
        );
    }

    /// An external track between embedded ones is not in the file: the
    /// file's streams are the embedded tracks around it.
    #[test]
    fn an_external_track_takes_no_place_among_the_files_streams() {
        let tracks = item_subtitles(&[false, true, false]);
        let plan = direct(Some((0, SubtitleDelivery::Embedded)));
        assert_eq!(
            stream_tracks(&tracks, &plan, &ids(&["e0", "e1"]), None),
            [Some(0), Some(2)]
        );
    }

    #[test]
    fn a_converted_outputs_one_subtitle_is_the_planned_track_unless_burned_in() {
        let tracks = item_subtitles(&[false, false]);
        let copied = converted(
            1,
            SubtitleAction::Copy {
                format: spoolframe_types::SubtitleFormat::Srt,
            },
        );
        let burned = converted(
            1,
            SubtitleAction::BurnIn {
                format: spoolframe_types::SubtitleFormat::Pgs,
            },
        );
        assert_eq!(
            (
                stream_tracks(&tracks, &copied, &ids(&["out"]), None),
                stream_tracks(&tracks, &burned, &ids(&["out"]), None),
            ),
            (vec![Some(1)], vec![None])
        );
    }

    /// An item with `n` audio tracks.
    fn item_audio(n: usize) -> MediaTracks {
        MediaTracks {
            audio: (0..n)
                .map(|_| spoolframe_types::AudioTrack {
                    language: Some("eng".into()),
                    title: None,
                    channels: Some(2),
                    default: false,
                    role: spoolframe_types::AudioRole::Main,
                })
                .collect(),
            ..MediaTracks::default()
        }
    }

    /// A conversion carrying audio track `index`.
    fn converted_audio(index: u32) -> PlaybackPlan {
        PlaybackPlan::Converted {
            delivery: spoolframe_types::Delivery::Progressive,
            container: spoolframe_types::Container::Matroska,
            video: None,
            audio: Some(spoolframe_protocol::ConvertedAudio {
                index,
                action: spoolframe_protocol::AudioAction::Copy {
                    codec: spoolframe_types::AudioCodec::Aac,
                },
            }),
            subtitle: None,
            reasons: Vec::new(),
            ladder: Vec::new(),
            source_codec: None,
        }
    }

    #[test]
    fn a_direct_plays_audio_streams_are_the_items_tracks_in_order() {
        assert_eq!(
            audio_stream_tracks(&item_audio(3), &direct(None), 3),
            [Some(0), Some(1), Some(2)]
        );
    }

    #[test]
    fn a_conversions_one_audio_stream_is_its_planned_track() {
        assert_eq!(
            audio_stream_tracks(&item_audio(3), &converted_audio(2), 1),
            [Some(2)]
        );
    }

    #[test]
    fn picking_the_audio_playing_does_nothing() {
        assert_eq!(
            audio_pick(&[Some(0), Some(1)], Some(1), true, 1),
            AudioPick::Playing
        );
    }

    #[test]
    fn a_direct_play_switches_to_the_tracks_stream() {
        assert_eq!(
            audio_pick(&[Some(0), Some(1), Some(2)], Some(0), true, 2),
            AudioPick::Stream(2)
        );
    }

    #[test]
    fn a_conversion_is_planned_again_for_another_track() {
        assert_eq!(audio_pick(&[Some(2)], Some(0), false, 0), AudioPick::Replan);
    }

    #[test]
    fn a_direct_play_without_the_tracks_stream_starts_again() {
        assert_eq!(audio_pick(&[Some(0)], Some(0), true, 1), AudioPick::Restart);
    }
}
