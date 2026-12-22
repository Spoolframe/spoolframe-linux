//! An album's discs: its tracks in the order they play, and where each
//! disc begins. A track's number is its place on its own disc, so an album
//! of several numbers its tracks from 1 again on each.

use std::collections::BTreeSet;

use spoolframe_types::Item;

/// `children` by disc, then by number, when they are the tracks of more
/// than one disc; as the server gave them otherwise. A track with no disc
/// comes after the discs, one with no number at its disc's end.
pub fn in_order(mut children: Vec<Item>) -> Vec<Item> {
    if several(&children) {
        // Stable: what says neither keeps the server's order.
        children.sort_by_key(|item| {
            let (disc, number) = match item {
                Item::Track(t) => (t.disc, t.track),
                _ => (None, None),
            };
            (
                disc.is_none(),
                disc.unwrap_or_default(),
                number.is_none(),
                number.unwrap_or_default(),
            )
        });
    }
    children
}

/// The headings of `tracks`, which are [`in_order`]: each with the index
/// of the track it goes over. None for an album of one disc, or whose
/// tracks name none.
pub fn headings(tracks: &[Item]) -> Vec<(usize, String)> {
    if !several(tracks) {
        return Vec::new();
    }
    let mut over = Vec::new();
    let mut last = None;
    for (index, track) in tracks.iter().enumerate() {
        let disc = disc_of(track);
        if last != Some(disc) {
            let heading = match disc {
                Some(n) => format!("Disc {n}"),
                None => "Other tracks".to_owned(),
            };
            over.push((index, heading));
            last = Some(disc);
        }
    }
    over
}

fn several(tracks: &[Item]) -> bool {
    tracks
        .iter()
        .filter_map(disc_of)
        .collect::<BTreeSet<_>>()
        .len()
        > 1
}

fn disc_of(item: &Item) -> Option<u32> {
    match item {
        Item::Track(t) => t.disc,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tracks titled as they are given, of these discs and numbers.
    fn tracks(places: &[(Option<u32>, Option<u32>)]) -> Vec<Item> {
        places
            .iter()
            .enumerate()
            .map(|(given, &(disc, number))| {
                let mut item = crate::mock::track(&format!("t{given}"), &given.to_string());
                if let Item::Track(t) = &mut item {
                    (t.disc, t.track) = (disc, number);
                }
                item
            })
            .collect()
    }

    /// Where each track in play order was given.
    fn order(places: &[(Option<u32>, Option<u32>)]) -> Vec<String> {
        in_order(tracks(places))
            .iter()
            .map(|item| match item {
                Item::Track(t) => t.title.clone(),
                other => panic!("not a track: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn tracks_of_several_discs_go_by_disc_then_number() {
        let places = [
            (Some(2), Some(1)),
            (Some(1), Some(2)),
            (Some(2), Some(2)),
            (Some(1), Some(1)),
        ];
        assert_eq!(order(&places), ["3", "1", "0", "2"]);
    }

    #[test]
    fn a_track_with_no_disc_goes_after_the_discs() {
        let places = [(None, Some(1)), (Some(2), Some(1)), (Some(1), Some(1))];
        assert_eq!(order(&places), ["2", "1", "0"]);
    }

    #[test]
    fn a_track_with_no_number_ends_its_disc() {
        let places = [(Some(1), None), (Some(1), Some(1)), (Some(2), Some(1))];
        assert_eq!(order(&places), ["1", "0", "2"]);
    }

    #[test]
    fn one_disc_keeps_the_servers_order() {
        let places = [(Some(1), Some(2)), (None, Some(3)), (Some(1), Some(1))];
        assert_eq!(order(&places), ["0", "1", "2"]);
    }

    #[test]
    fn each_disc_has_a_heading_over_its_first_track() {
        let tracks = tracks(&[
            (Some(1), Some(1)),
            (Some(1), Some(2)),
            (Some(3), Some(1)),
            (None, None),
        ]);
        assert_eq!(
            headings(&tracks),
            [
                (0, "Disc 1".to_owned()),
                (2, "Disc 3".to_owned()),
                (3, "Other tracks".to_owned()),
            ]
        );
    }

    #[test]
    fn one_disc_has_no_heading() {
        let tracks = tracks(&[(Some(1), Some(1)), (Some(1), Some(2)), (None, Some(3))]);
        assert_eq!(headings(&tracks), []);
    }
}
