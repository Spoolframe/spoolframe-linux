//! How a show's page lists its episodes, by the show's type (P9-12, the
//! LinuxShowTypes board): Regular by season; Periodic by air date, a tab
//! per year, newest first; Anime by season or in one absolute order
//! across the seasons, as the user chose, kept on the server per show.

use std::cell::RefCell;
use std::collections::HashMap;

use spoolframe_linux_core::backend::{EpisodeOrder, Session, ShowEpisodes, ShowType};
use spoolframe_types::{CalendarDate, Item, MediaId, Season};

/// How a show page lists its episodes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ShowKind {
    /// By season, under season tabs.
    #[default]
    Regular,
    /// By air date: a tab per year, newest first.
    Periodic,
    /// By season, or in absolute order (`order`), each regular episode
    /// with its number across the seasons.
    Anime {
        order: EpisodeOrder,
        numbers: HashMap<MediaId, u32>,
    },
}

impl ShowKind {
    /// The kind for a show of `show_type`, with its `episodes` when an
    /// anime's were read. An anime whose numbers did not come is listed
    /// by season, as a regular show: it has no absolute order to offer.
    pub fn of(show_type: Option<ShowType>, episodes: Option<ShowEpisodes>) -> Self {
        match (show_type, episodes) {
            (Some(ShowType::Periodic), _) => ShowKind::Periodic,
            (Some(ShowType::Anime), Some(episodes)) if !episodes.absolute.is_empty() => {
                ShowKind::Anime {
                    order: match episodes.order {
                        EpisodeOrder::Absolute => EpisodeOrder::Absolute,
                        _ => EpisodeOrder::Seasons,
                    },
                    numbers: episodes
                        .absolute
                        .into_iter()
                        .map(|n| (n.episode, n.number))
                        .collect(),
                }
            }
            _ => ShowKind::Regular,
        }
    }
}

/// The kind of each show whose episodes cards name, as last read: a
/// Periodic show's episode is named by its date, an anime's in absolute
/// order by its number, wherever it shows (Continue watching, Next up).
#[derive(Debug, Default)]
pub struct ShowKinds(RefCell<HashMap<MediaId, ShowKind>>);

impl ShowKinds {
    /// `kinds` as now known, over those known before.
    pub fn learn(&self, kinds: HashMap<MediaId, ShowKind>) {
        self.0.borrow_mut().extend(kinds);
    }

    /// Show `show`'s kind; Regular when it was never read.
    pub fn of(&self, show: &MediaId) -> ShowKind {
        self.0.borrow().get(show).cloned().unwrap_or_default()
    }
}

/// How show `show` of `show_type` lists its episodes: an anime's numbers
/// and order are read for it, and without them it is Regular.
pub async fn kind_for(
    session: &dyn Session,
    show: &MediaId,
    show_type: Option<ShowType>,
) -> ShowKind {
    let episodes = match show_type {
        Some(ShowType::Anime) => match session.show_episodes(show).await {
            Ok(episodes) => Some(episodes),
            Err(e) => {
                tracing::warn!(error = %e, "an anime's episode order not read");
                None
            }
        },
        _ => None,
    };
    ShowKind::of(show_type, episodes)
}

/// Show `show`'s kind, its type read from the server; Regular when that
/// cannot be read.
pub async fn kind_of(session: &dyn Session, show: &MediaId) -> ShowKind {
    match session.item_detail(show).await {
        Ok(detail) => kind_for(session, show, detail.show_type).await,
        Err(_) => ShowKind::Regular,
    }
}

/// The kinds of the shows `items`' episodes are of, each read once.
pub async fn kinds_of(session: &dyn Session, items: &[&Item]) -> HashMap<MediaId, ShowKind> {
    let mut shows: Vec<MediaId> = items
        .iter()
        .filter_map(|item| match item {
            Item::Episode(e) => Some(e.show_id.clone()),
            _ => None,
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    shows.retain(|show| seen.insert(show.clone()));
    let mut kinds = HashMap::new();
    // One after another: Home holds a few shows, and the SDK keeps reads.
    for show in shows {
        let kind = kind_of(session, &show).await;
        kinds.insert(show, kind);
    }
    kinds
}

/// An episode's line under its show on a card, "S2 · E4 · Title", with
/// its date ("24 Nov 2025 · Title") or number ("29 · Title") as its
/// show's kind names it.
pub fn card_line(item: &Item, kind: &ShowKind) -> Option<String> {
    let Item::Episode(e) = item else { return None };
    Some(format!("{} · {}", place(item, kind), e.title))
}

/// One line of an episode list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A season's start in absolute order: "Season 2".
    Divider(String),
    /// An episode: its row's title, and what its line under starts with
    /// before how long it is ("[Guest]", "S2 · E1").
    Episode {
        /// Boxed: an item is several times a divider's size.
        item: Box<Item>,
        title: String,
        lead: Option<String>,
    },
}

/// A season's episodes by number: "4. Title".
pub fn season_entries(episodes: &[Item]) -> Vec<Entry> {
    episodes
        .iter()
        .filter_map(|item| match item {
            Item::Episode(e) => Some(Entry::Episode {
                item: Box::new(item.clone()),
                title: format!("{}. {}", e.episode, e.title),
                lead: None,
            }),
            _ => None,
        })
        .collect()
}

/// The year tabs of a Periodic show: each year an episode aired in,
/// newest first, with its episodes newest first. Episodes with no air
/// date come last, under "No date".
pub fn years(seasons: &[(Season, Vec<Item>)]) -> Vec<(String, Vec<Item>)> {
    let mut dated: Vec<(CalendarDate, Item)> = Vec::new();
    let mut undated: Vec<Item> = Vec::new();
    for item in seasons.iter().flat_map(|(_, e)| e.iter()) {
        match item {
            Item::Episode(e) => match e.air_date {
                Some(date) => dated.push((date, item.clone())),
                None => undated.push(item.clone()),
            },
            _ => continue,
        }
    }
    dated.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
    let mut tabs: Vec<(String, Vec<Item>)> = Vec::new();
    for (date, item) in dated {
        let year = date.year().to_string();
        match tabs.last_mut() {
            Some((last, items)) if *last == year => items.push(item),
            _ => tabs.push((year, vec![item])),
        }
    }
    if !undated.is_empty() {
        tabs.push(("No date".to_owned(), undated));
    }
    tabs
}

/// A Periodic year's episodes: the day it aired, then its title (often
/// the guest) under it.
pub fn dated_entries(episodes: &[Item]) -> Vec<Entry> {
    episodes
        .iter()
        .filter_map(|item| match item {
            Item::Episode(e) => Some(Entry::Episode {
                item: Box::new(item.clone()),
                title: e
                    .air_date
                    .map(air_day)
                    .unwrap_or_else(|| format!("Episode {}", e.episode)),
                lead: Some(e.title.clone()),
            }),
            _ => None,
        })
        .collect()
}

/// An anime in absolute order: each numbered episode by its number,
/// "29. Title", with "S2 · E1" under it, and a divider where each season
/// after the first starts. Specials have no number and are left out.
pub fn absolute_entries(
    seasons: &[(Season, Vec<Item>)],
    numbers: &HashMap<MediaId, u32>,
) -> Vec<Entry> {
    let mut numbered: Vec<(u32, &Season, &Item)> = seasons
        .iter()
        .flat_map(|(season, episodes)| episodes.iter().map(move |e| (season, e)))
        .filter_map(|(season, item)| Some((*numbers.get(item.id())?, season, item)))
        .collect();
    numbered.sort_by_key(|(n, _, _)| *n);
    let mut entries = Vec::new();
    let mut last_season: Option<&MediaId> = None;
    for (number, season, item) in numbered {
        let Item::Episode(e) = item else { continue };
        if last_season.is_some_and(|last| *last != season.id) {
            entries.push(Entry::Divider(season.title.clone()));
        }
        last_season = Some(&season.id);
        entries.push(Entry::Episode {
            item: Box::new(item.clone()),
            title: format!("{number}. {}", e.title),
            lead: Some(format!("S{} · E{}", e.season, e.episode)),
        });
    }
    entries
}

/// Where `item` is, as the show page's Play or Resume names it: "S2 ·
/// E4", the day it aired for a Periodic show ("24 Nov 2025"), its
/// absolute number for an anime read in absolute order ("29").
pub fn place(item: &Item, kind: &ShowKind) -> String {
    let Item::Episode(e) = item else {
        return String::new();
    };
    match kind {
        ShowKind::Periodic => match e.air_date {
            Some(date) => crate::pages::air_date(date),
            None => format!("S{} · E{}", e.season, e.episode),
        },
        ShowKind::Anime {
            order: EpisodeOrder::Absolute,
            numbers,
        } => match numbers.get(&e.id) {
            Some(n) => n.to_string(),
            None => format!("S{} · E{}", e.season, e.episode),
        },
        _ => format!("S{} · E{}", e.season, e.episode),
    }
}

/// An air date with its day, as a Periodic show's rows lead: "Wed 26 Nov
/// 2025".
pub fn air_day(date: CalendarDate) -> String {
    gtk::glib::DateTime::from_utc(
        i32::from(date.year()),
        i32::from(date.month()),
        i32::from(date.day()),
        12,
        0,
        0.0,
    )
    .and_then(|d| d.format("%a %-d %b %Y"))
    .map(|s| s.to_string())
    .unwrap_or_else(|_| date.to_string())
}

/// "28 of 38 watched", or "All 38 watched".
pub fn watched_line(episodes: &[&Item]) -> String {
    let total = episodes.len();
    let seen = episodes
        .iter()
        .filter(|e| matches!(e, Item::Episode(e) if e.playback.watched))
        .count();
    if seen == total {
        format!("All {total} watched")
    } else {
        format!("{seen} of {total} watched")
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_linux_core::backend::{AbsoluteNumber, Numbering};
    use spoolframe_types::{Episode, MediaKind, Namespace, PlaybackState};

    use super::*;

    type SeasonEpisodes = (Season, Vec<Item>);

    fn id(kind: MediaKind, key: &str) -> MediaId {
        MediaId::new(Namespace::Plex, kind, key).unwrap()
    }

    fn season(n: u32) -> Season {
        Season {
            id: id(MediaKind::Season, &format!("s{n}")),
            show_id: id(MediaKind::Show, "show"),
            show_title: None,
            season: n,
            title: format!("Season {n}"),
            artwork: Vec::new(),
        }
    }

    fn episode(season: u32, n: u32, aired: Option<(u16, u8, u8)>) -> Item {
        Item::Episode(Episode {
            id: id(MediaKind::Episode, &format!("s{season}e{n}")),
            show_id: id(MediaKind::Show, "show"),
            show_title: None,
            season_id: id(MediaKind::Season, &format!("s{season}")),
            season,
            episode: n,
            title: format!("Episode {season}-{n}"),
            summary: None,
            duration: None,
            artwork: Vec::new(),
            playback: PlaybackState::default(),
            content_rating: None,
            year: None,
            air_date: aired.and_then(|(y, m, d)| CalendarDate::new(y, m, d)),
            cast: Vec::new(),
            merge: Default::default(),
        })
    }

    fn titles(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| match e {
                Entry::Divider(t) => format!("— {t}"),
                Entry::Episode { title, .. } => title.clone(),
            })
            .collect()
    }

    /// The Great War's shape: weekly episodes across seasons and years.
    fn periodic() -> Vec<SeasonEpisodes> {
        vec![
            (
                season(2),
                vec![
                    episode(2, 1, Some((2015, 1, 1))),
                    episode(2, 2, Some((2015, 12, 31))),
                ],
            ),
            (
                season(3),
                vec![episode(3, 1, Some((2016, 1, 7))), episode(3, 2, None)],
            ),
        ]
    }

    #[test]
    fn a_periodic_show_has_a_tab_per_year_newest_first() {
        let tabs: Vec<String> = years(&periodic()).into_iter().map(|(y, _)| y).collect();
        assert_eq!(tabs, ["2016", "2015", "No date"]);
    }

    #[test]
    fn a_year_lists_its_episodes_newest_first_by_day() {
        let tabs = years(&periodic());
        let (_, year) = &tabs[1];
        assert_eq!(
            titles(&dated_entries(year)),
            ["Thu 31 Dec 2015", "Thu 1 Jan 2015"]
        );
    }

    #[test]
    fn a_periodic_show_resumes_by_date() {
        let item = episode(2, 1, Some((2025, 11, 24)));
        assert_eq!(place(&item, &ShowKind::Periodic), "24 Nov 2025");
    }

    /// Re:ZERO's shape: a special in season 0, two seasons numbered on.
    fn anime() -> (Vec<SeasonEpisodes>, HashMap<MediaId, u32>) {
        let seasons = vec![
            (season(0), vec![episode(0, 1, None)]),
            (season(1), vec![episode(1, 1, None), episode(1, 2, None)]),
            (season(2), vec![episode(2, 1, None)]),
        ];
        let numbers = [("s1e1", 1), ("s1e2", 2), ("s2e1", 3)]
            .into_iter()
            .map(|(key, n)| (id(MediaKind::Episode, key), n))
            .collect();
        (seasons, numbers)
    }

    #[test]
    fn absolute_order_numbers_across_seasons_with_a_divider_and_no_specials() {
        let (seasons, numbers) = anime();
        assert_eq!(
            titles(&absolute_entries(&seasons, &numbers)),
            [
                "1. Episode 1-1",
                "2. Episode 1-2",
                "— Season 2",
                "3. Episode 2-1"
            ]
        );
    }

    #[test]
    fn an_absolute_row_keeps_its_season_and_episode() {
        let (seasons, numbers) = anime();
        let Entry::Episode { lead, .. } = &absolute_entries(&seasons, &numbers)[3] else {
            panic!("an episode");
        };
        assert_eq!(lead.as_deref(), Some("S2 · E1"));
    }

    #[test]
    fn an_anime_resumes_by_its_number_in_absolute_order_only() {
        let (_, numbers) = anime();
        let item = episode(2, 1, None);
        let absolute = ShowKind::Anime {
            order: EpisodeOrder::Absolute,
            numbers: numbers.clone(),
        };
        let seasons = ShowKind::Anime {
            order: EpisodeOrder::Seasons,
            numbers,
        };
        assert_eq!(
            (place(&item, &absolute), place(&item, &seasons)),
            ("3".to_owned(), "S2 · E1".to_owned())
        );
    }

    /// A card names a Periodic show's episode by its date, an anime's in
    /// absolute order by its number, any other by season and episode.
    #[test]
    fn a_card_names_an_episode_as_its_show_s_kind_does() {
        let (_, numbers) = anime();
        let aired = episode(2, 1, Some((2025, 11, 24)));
        let absolute = ShowKind::Anime {
            order: EpisodeOrder::Absolute,
            numbers,
        };
        assert_eq!(
            [
                card_line(&aired, &ShowKind::Periodic),
                card_line(&aired, &absolute),
                card_line(&aired, &ShowKind::Regular),
            ],
            [
                Some("24 Nov 2025 · Episode 2-1".to_owned()),
                Some("3 · Episode 2-1".to_owned()),
                Some("S2 · E1 · Episode 2-1".to_owned()),
            ]
        );
    }

    /// A show never read is Regular.
    #[test]
    fn a_show_not_yet_read_is_regular() {
        let kinds = ShowKinds::default();
        kinds.learn([(id(MediaKind::Show, "war"), ShowKind::Periodic)].into());
        assert_eq!(
            (
                kinds.of(&id(MediaKind::Show, "war")),
                kinds.of(&id(MediaKind::Show, "other"))
            ),
            (ShowKind::Periodic, ShowKind::Regular)
        );
    }

    /// Home's episodes' shows are each read once, by their type.
    #[test]
    fn the_kinds_of_home_s_shows_are_read_from_their_type() {
        use spoolframe_linux_core::backend::ItemDetail;
        use spoolframe_linux_core::mock::shell::MockCatalog;
        let show = spoolframe_types::Show {
            id: id(MediaKind::Show, "show"),
            title: "The Great War".into(),
            year: None,
            summary: None,
            artwork: Vec::new(),
            content_rating: None,
            genres: Vec::new(),
            season_count: None,
            cast: Vec::new(),
            last_aired: None,
            merge: Default::default(),
        };
        let session = MockCatalog::new().with_detail(ItemDetail {
            item: Item::Show(show),
            children: Vec::new(),
            playlists: Vec::new(),
            liked: None,
            liked_children: Vec::new(),
            copies: None,
            show_type: Some(ShowType::Periodic),
        });
        let (one, two) = (episode(2, 1, None), episode(2, 2, None));
        let kinds = spoolframe_linux_core::testing::ready(kinds_of(&session, &[&one, &two]));
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
            [(id(MediaKind::Show, "show"), ShowKind::Periodic)]
        );
    }

    #[test]
    fn a_show_s_kind_follows_its_type() {
        let episodes = ShowEpisodes {
            episodes: Vec::new(),
            absolute: vec![AbsoluteNumber {
                episode: id(MediaKind::Episode, "s1e1"),
                number: 1,
            }],
            numbered_by: Numbering::Counted,
            order: EpisodeOrder::Absolute,
        };
        assert_eq!(ShowKind::of(None, None), ShowKind::Regular);
        assert_eq!(
            ShowKind::of(Some(ShowType::Periodic), None),
            ShowKind::Periodic
        );
        assert!(matches!(
            ShowKind::of(Some(ShowType::Anime), Some(episodes)),
            ShowKind::Anime {
                order: EpisodeOrder::Absolute,
                ..
            }
        ));
        // No numbers came: by season, as a regular show.
        assert_eq!(ShowKind::of(Some(ShowType::Anime), None), ShowKind::Regular);
    }
}
