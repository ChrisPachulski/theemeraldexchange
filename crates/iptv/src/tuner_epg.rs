//! Which XMLTV channel is this antenna channel? A tuner's lineup gives a
//! guide number ("5.1") and a station name ("WEWS-HD"), never a guide id.
//!
//! A match needs two things to agree, or it is not made:
//!
//! - **The feed lists channel numbers** (a `<display-name>` that is, or starts
//!   or ends with, the guide number, as over-the-air listings do). Among the
//!   feed channels on our number, exactly one must also agree with the name:
//!   it carries the lineup's callsign, or one of its names is the lineup's
//!   name, or the lineup's name is one of its words (a network affiliation:
//!   lineup "ABC", feed "5.1 WEWS" / "ABC"). If channels on our number exist
//!   and none or several agree, the channel is unmatched: a number alone is
//!   a guess (another market's 5.1), and so is a name alone.
//! - **The feed lists no such number** (callsign-keyed feeds:
//!   `WEWS-DT.us`). The existing resolver's callsign index (`epg_resolve`)
//!   gives the ids that carry the callsign, and exactly one must be the lineup's
//!   sub-channel: `wews`, `wews-dt`, `wewsdt1` for x.1, `wews-dt2` /
//!   `wewsdt2` for x.2. A main-channel id is never given to a sub-channel.
//!
//! Everything else is reported as unmatched, for an admin to set by hand
//! (`manual_epg_id` in `tuner_epg`, which always wins).

use std::collections::HashSet;

use sqlx::SqlitePool;

use crate::epg_resolve::{EpgNameIndex, epg_id, ids_of_callsign, normalize_channel_name};
use crate::xmltv::ChannelDef;

/// How a match was made (stored in `tuner_epg.matched_by`).
pub const BY_NUMBER_CALLSIGN: &str = "number+callsign";
pub const BY_NUMBER_NAME: &str = "number+name";
pub const BY_NUMBER_AFFILIATION: &str = "number+affiliation";
pub const BY_CALLSIGN: &str = "callsign";

/// What a callsign may be followed by in an id or a name and still be that
/// station ("WEWS-DT", "WEWSHD", "WEWS-TV").
const STATION_SUFFIXES: [&str; 6] = ["", "dt", "hd", "tv", "ld", "cd"];

/// "5.1" from "5.1", "5-1" or "5_1"; None when it is not major.minor.
fn number(s: &str) -> Option<(u32, u32)> {
    let (major, minor) = s.trim().split_once(['.', '-', '_'])?;
    let digits = |p: &str| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit());
    (digits(major) && digits(minor)).then(|| (major.parse().unwrap(), minor.parse().unwrap()))
}

/// The channel number a display name states: the whole name, or its first or
/// last word ("5.1", "5.1 WEWS-HD", "WEWS 5-1").
fn stated_number(name: &str) -> Option<(u32, u32)> {
    let name = name.trim();
    let mut words = name.split_whitespace();
    let first = words.next()?;
    number(first).or_else(|| number(words.next_back()?))
}

/// A US callsign leading the lineup name: "WEWS" of "WEWS-HD", "KDKA" of
/// "KDKA", None for "ABC" or "Grit".
fn callsign(name: &str) -> Option<String> {
    let lead: String = name
        .trim()
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_uppercase();
    let rest = &name.trim()[lead.len()..];
    let known_tail = STATION_SUFFIXES.iter().any(|s| {
        lead.len() > 3 + s.len() && lead.to_ascii_lowercase().ends_with(s) && !s.is_empty()
    });
    // "WEWSDT": the suffix is glued on.
    let lead = match STATION_SUFFIXES.iter().filter(|s| !s.is_empty()).find(|s| {
        known_tail && lead.to_ascii_lowercase().ends_with(**s) && lead.len() - s.len() >= 3
    }) {
        Some(s) if lead.len() - s.len() <= 4 && lead.len() > 4 => {
            lead[..lead.len() - s.len()].to_string()
        }
        _ => lead,
    };
    let shape = (3..=4).contains(&lead.len()) && matches!(lead.as_bytes()[0], b'W' | b'K');
    // "KIDS TV" is a name, "KDKA-TV" a callsign: nothing but a station suffix
    // or a sub-channel digit may follow.
    let tail: String = rest
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    let tail_ok = STATION_SUFFIXES.iter().any(|s| {
        tail.strip_prefix(s)
            .is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()))
    });
    (shape && tail_ok).then_some(lead)
}

/// `word` is the callsign, alone or with a station suffix and a digit.
fn is_station_word(word: &str, callsign: &str) -> bool {
    let word = word.to_ascii_lowercase();
    let Some(rest) = word.strip_prefix(&callsign.to_ascii_lowercase()) else {
        return false;
    };
    STATION_SUFFIXES.iter().any(|s| {
        rest.strip_prefix(s)
            .is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// The id's station part: "wews-dt2.us" -> "wewsdt2".
fn stem(id: &str) -> String {
    id.split('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Match one lineup channel against one feed's channel list. `eligible` is
/// the feed ids that may be matched (those with programmes, or all of a feed
/// whose programmes have not streamed in yet); `index` is the resolver's
/// index over the same defs. Returns the feed id and how it was matched.
pub fn match_channel(
    guide_number: &str,
    name: &str,
    defs: &[ChannelDef],
    eligible: &HashSet<String>,
    index: &EpgNameIndex,
) -> Option<(String, &'static str)> {
    let ours = number(guide_number)?;
    let cs = callsign(name);
    let key = normalize_channel_name(Some(name));
    let usable = |d: &&ChannelDef| epg_id(Some(&d.id)).is_some_and(|id| eligible.contains(&id));

    let on_number: Vec<&ChannelDef> = defs
        .iter()
        .filter(usable)
        .filter(|d| d.names.iter().any(|n| stated_number(n) == Some(ours)))
        .collect();
    if !on_number.is_empty() {
        let agrees = |d: &ChannelDef| -> Option<&'static str> {
            if let Some(cs) = &cs
                && (d
                    .names
                    .iter()
                    .flat_map(|n| words(n))
                    .any(|w| is_station_word(w, cs))
                    || is_station_word(&stem(&d.id), cs)
                    || words(&d.id).any(|w| is_station_word(w, cs)))
            {
                return Some(BY_NUMBER_CALLSIGN);
            }
            let key = key.as_deref()?;
            // A name with its number taken off: "5.1 WEWS-HD" is "WEWS-HD".
            let bare = |n: &str| {
                let kept: Vec<&str> = n
                    .split_whitespace()
                    .filter(|w| number(w).is_none())
                    .collect();
                normalize_channel_name(Some(&kept.join(" ")))
            };
            if d.names.iter().any(|n| bare(n).as_deref() == Some(key)) {
                return Some(BY_NUMBER_NAME);
            }
            d.names
                .iter()
                .flat_map(|n| words(n))
                .any(|w| normalize_channel_name(Some(w)).as_deref() == Some(key))
                .then_some(BY_NUMBER_AFFILIATION)
        };
        let mut hits = on_number
            .iter()
            .filter_map(|d| Some((epg_id(Some(&d.id))?, agrees(d)?)));
        let first = hits.next()?;
        // Two feed channels on our number that both fit: not ours to choose.
        return hits.all(|h| h.0 == first.0).then_some(first);
    }

    // No numbers to go by: the callsign, and only for the right sub-channel.
    let cs = cs?.to_ascii_lowercase();
    let minor = ours.1;
    let fits = |id: &String| {
        let stem = stem(id);
        let Some(rest) = stem.strip_prefix(&cs) else {
            return false;
        };
        STATION_SUFFIXES.iter().any(|s| {
            rest.strip_prefix(s).is_some_and(|d| {
                if minor == 1 {
                    d.is_empty() || d == "1"
                } else {
                    d == minor.to_string()
                }
            })
        })
    };
    let mut ids: Vec<String> = ids_of_callsign(index, &cs)
        .into_iter()
        .filter(|id| eligible.contains(id) && fits(id))
        .collect();
    ids.sort();
    ids.dedup();
    match ids.as_slice() {
        [one] => Some((one.clone(), BY_CALLSIGN)),
        _ => None,
    }
}

// ---- storage -------------------------------------------------------------------------

/// A tuner channel as the matcher and the admin lineup see it.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TunerGuide {
    pub stream_id: i64,
    pub guide_number: String,
    pub name: String,
    pub manual_epg_id: Option<String>,
    pub matched_epg_id: Option<String>,
    pub matched_by: Option<String>,
}

impl TunerGuide {
    /// The guide id in force: the manual one, else the matched one.
    pub fn epg_id(&self) -> Option<&str> {
        self.manual_epg_id
            .as_deref()
            .or(self.matched_epg_id.as_deref())
    }
}

/// Every enabled tuner channel with its guide state.
pub async fn channels(pool: &SqlitePool) -> sqlx::Result<Vec<TunerGuide>> {
    sqlx::query_as(
        "SELECT c.stream_id, COALESCE(c.guide_number, '') AS guide_number, c.name,
                e.manual_epg_id, e.matched_epg_id, e.matched_by
           FROM channels c LEFT JOIN tuner_epg e ON e.stream_id = c.stream_id
          WHERE c.source = 'tuner' ORDER BY c.stream_id",
    )
    .fetch_all(pool)
    .await
}

/// Forget every automatic match (a sync is about to make them again) and
/// return what they were, for [`restore_matches`]. Manual ids stay, and stay
/// in force on `channels`.
pub async fn reset_matches(
    pool: &SqlitePool,
    now: &str,
) -> sqlx::Result<Vec<(i64, String, String)>> {
    let before: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT stream_id, matched_epg_id, COALESCE(matched_by, '') FROM tuner_epg
          WHERE matched_epg_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    sqlx::query("UPDATE tuner_epg SET matched_epg_id = NULL, matched_by = NULL, updated_at = ?")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE channels SET epg_resolved_id =
           (SELECT e.manual_epg_id FROM tuner_epg e WHERE e.stream_id = channels.stream_id)
          WHERE source = 'tuner'",
    )
    .execute(pool)
    .await?;
    Ok(before)
}

/// After a sync: a channel the sync did not match again keeps the match it
/// had, as long as that guide id still has programmes to come. A feed that
/// was down for one sync must not blank a guide that is still on disk.
pub async fn restore_matches(
    pool: &SqlitePool,
    before: &[(i64, String, String)],
    now: &str,
) -> sqlx::Result<usize> {
    let mut restored = 0;
    for (stream_id, id, by) in before {
        let unmatched: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM channels c LEFT JOIN tuner_epg e ON e.stream_id = c.stream_id
              WHERE c.stream_id = ? AND c.source = 'tuner' AND e.matched_epg_id IS NULL",
        )
        .bind(stream_id)
        .fetch_optional(pool)
        .await?;
        let alive: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM epg_programs WHERE channel_id = ? AND stop_utc > ? LIMIT 1",
        )
        .bind(id)
        .bind(now)
        .fetch_optional(pool)
        .await?;
        if unmatched.is_some() && alive.is_some() {
            set_match(pool, *stream_id, id, by, now).await?;
            restored += 1;
        }
    }
    Ok(restored)
}

/// Record an automatic match and put it in force unless a manual id is set.
pub async fn set_match(
    pool: &SqlitePool,
    stream_id: i64,
    epg_id: &str,
    by: &str,
    now: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO tuner_epg (stream_id, matched_epg_id, matched_by, updated_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(stream_id) DO UPDATE SET matched_epg_id = excluded.matched_epg_id,
           matched_by = excluded.matched_by, updated_at = excluded.updated_at",
    )
    .bind(stream_id)
    .bind(epg_id)
    .bind(by)
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE channels SET epg_resolved_id = ?2 WHERE stream_id = ?1 AND source = 'tuner'
            AND NOT EXISTS (SELECT 1 FROM tuner_epg e
                             WHERE e.stream_id = ?1 AND e.manual_epg_id IS NOT NULL)",
    )
    .bind(stream_id)
    .bind(epg_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Set (or with None clear) the guide id an admin chose for a tuner channel.
/// False when `stream_id` is not a tuner channel. In force at once; clearing
/// falls back to the last automatic match.
pub async fn set_manual(
    pool: &SqlitePool,
    stream_id: i64,
    epg_id: Option<&str>,
    now: &str,
) -> sqlx::Result<bool> {
    let known: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM channels WHERE stream_id = ? AND source = 'tuner'")
            .bind(stream_id)
            .fetch_optional(pool)
            .await?;
    if known.is_none() {
        return Ok(false);
    }
    // Guide ids are stored trimmed and lowercased everywhere.
    let epg_id = self::epg_id(epg_id);
    sqlx::query(
        "INSERT INTO tuner_epg (stream_id, manual_epg_id, updated_at) VALUES (?, ?, ?)
         ON CONFLICT(stream_id) DO UPDATE SET manual_epg_id = excluded.manual_epg_id,
           updated_at = excluded.updated_at",
    )
    .bind(stream_id)
    .bind(epg_id)
    .bind(now)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE channels SET epg_resolved_id =
           (SELECT COALESCE(e.manual_epg_id, e.matched_epg_id) FROM tuner_epg e
             WHERE e.stream_id = channels.stream_id)
          WHERE stream_id = ? AND source = 'tuner'",
    )
    .bind(stream_id)
    .execute(pool)
    .await?;
    crate::epg::bump_generation();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epg_resolve::build_epg_name_index;

    fn def(id: &str, names: &[&str]) -> ChannelDef {
        ChannelDef {
            id: id.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
        }
    }

    fn run(number: &str, name: &str, defs: &[ChannelDef]) -> Option<(String, &'static str)> {
        let eligible: HashSet<String> = defs.iter().filter_map(|d| epg_id(Some(&d.id))).collect();
        let index = build_epg_name_index(defs, eligible.clone());
        match_channel(number, name, defs, &eligible, &index)
    }

    fn hit(id: &str, by: &'static str) -> Option<(String, &'static str)> {
        Some((id.to_string(), by))
    }

    #[test]
    fn callsigns_are_read_off_lineup_names() {
        for (name, want) in [
            ("WEWS-HD", Some("WEWS")),
            ("WEWSDT", Some("WEWS")),
            ("KDKA", Some("KDKA")),
            ("WKYC-DT2", Some("WKYC")),
            ("WOIO TV", Some("WOIO")),
            ("KYW", Some("KYW")),
            ("ABC", None),
            ("Grit", None),
            ("KIDS TV NETWORK", None),
            ("WEATHER", None),
            ("Bounce", None),
            ("", None),
        ] {
            assert_eq!(callsign(name).as_deref(), want, "{name}");
        }
    }

    #[test]
    fn numbers_are_read_off_display_names() {
        for (name, want) in [
            ("5.1", Some((5, 1))),
            ("5-1", Some((5, 1))),
            ("5.1 WEWS-HD", Some((5, 1))),
            ("WEWS 5.2", Some((5, 2))),
            ("WEWS-HD", None),
            ("Channel 5", None),
            ("2026", None),
            ("1.2.3", None),
        ] {
            assert_eq!(stated_number(name), want, "{name}");
        }
    }

    /// An over-the-air listing: every channel states its number.
    fn ota() -> Vec<ChannelDef> {
        vec![
            def("I5.1.wews", &["5.1 WEWS-HD", "5.1", "WEWS-HD", "ABC"]),
            def("I5.2.wews", &["5.2 GRIT", "5.2", "GRIT"]),
            def("I5.3.wews", &["5.3 LAFF", "5.3", "LAFF"]),
            def("I8.1.wjw", &["8.1 WJW", "8.1", "WJW FOX 8"]),
            def(
                "I3.1.wkyc",
                &["3.1 WKYC-HD", "3.1", "WKYC", "NBC Cleveland"],
            ),
        ]
    }

    #[test]
    fn a_number_and_a_callsign_name_or_affiliation_together_match() {
        let defs = ota();
        assert_eq!(
            run("5.1", "WEWS-HD", &defs),
            hit("i5.1.wews", BY_NUMBER_CALLSIGN)
        );
        assert_eq!(
            run("5.1", "WEWSDT", &defs),
            hit("i5.1.wews", BY_NUMBER_CALLSIGN)
        );
        assert_eq!(
            run("5-1", "WEWS", &defs),
            hit("i5.1.wews", BY_NUMBER_CALLSIGN)
        );
        // A sub-channel by its own name.
        assert_eq!(run("5.2", "Grit", &defs), hit("i5.2.wews", BY_NUMBER_NAME));
        assert_eq!(
            run("5.2", "GRIT HD", &defs),
            hit("i5.2.wews", BY_NUMBER_NAME)
        );
        // A lineup that names only the network.
        assert_eq!(
            run("8.1", "FOX", &defs),
            hit("i8.1.wjw", BY_NUMBER_AFFILIATION)
        );
        assert_eq!(
            run("3.1", "NBC", &defs),
            hit("i3.1.wkyc", BY_NUMBER_AFFILIATION)
        );
        // A sub-channel carrying the station's callsign is the station's
        // channel on THAT number, never its main one.
        assert_eq!(
            run("5.2", "WEWS-DT2", &defs),
            hit("i5.2.wews", BY_NUMBER_CALLSIGN)
        );
    }

    #[test]
    fn a_number_alone_or_a_name_alone_is_not_a_match() {
        let defs = ota();
        // Our 5.1 is another market's station: same number, another name.
        assert_eq!(run("5.1", "KSTP-HD", &defs), None);
        assert_eq!(run("5.1", "NBC", &defs), None);
        assert_eq!(run("5.2", "Bounce", &defs), None);
        // The right station on a number the feed does not list under it.
        assert_eq!(run("9.1", "FOX", &defs), None);
        assert_eq!(run("9.4", "Grit", &defs), None);
        // Not a channel number.
        assert_eq!(run("5", "WEWS-HD", &defs), None);
        assert_eq!(run("", "WEWS-HD", &defs), None);
        // Two feed channels on the number that both fit.
        let twice = [def("a", &["5.1 WEWS-HD"]), def("b", &["5.1", "WEWS-DT"])];
        assert_eq!(run("5.1", "WEWS-HD", &twice), None);
        // ...unless they are one id listed twice.
        let same = [def("a", &["5.1 WEWS-HD"]), def("A", &["5.1", "WEWS"])];
        assert_eq!(run("5.1", "WEWS-HD", &same), hit("a", BY_NUMBER_CALLSIGN));
    }

    /// A callsign-keyed feed: no channel numbers anywhere.
    fn keyed() -> Vec<ChannelDef> {
        vec![
            def("WEWS-DT.us", &["WEWS-DT", "ABC (WEWS) Cleveland, OH"]),
            def("WEWS-DT2.us", &["WEWS-DT2", "Grit (WEWS-DT2) Cleveland"]),
            def("WJW-DT.us", &["WJW-DT", "FOX (WJW) Cleveland, OH"]),
            def("WKYC-DT.us", &["WKYC-DT"]),
            def("WKYC-LD.us", &["WKYC-LD"]),
            def("ABC.us", &["ABC", "ABC East"]),
        ]
    }

    #[test]
    fn without_numbers_the_callsign_matches_its_own_sub_channel_only() {
        let defs = keyed();
        assert_eq!(run("5.1", "WEWS-HD", &defs), hit("wews-dt.us", BY_CALLSIGN));
        assert_eq!(run("8.1", "WJW", &defs), hit("wjw-dt.us", BY_CALLSIGN));
        assert_eq!(
            run("5.2", "WEWS-DT2", &defs),
            hit("wews-dt2.us", BY_CALLSIGN)
        );
        // 5.3 has no id of its own: not given the main channel's schedule.
        assert_eq!(run("5.3", "WEWS-DT3", &defs), None);
        // A sub-channel known only by its network name: nothing to go by.
        assert_eq!(run("5.2", "Grit", &defs), None);
        // A network name is not a station: "ABC" is not matched to ABC.us
        // (the national feed's schedule is not this affiliate's).
        assert_eq!(run("5.1", "ABC", &defs), None);
        // Two ids for the station's main channel: not ours to choose.
        assert_eq!(run("3.1", "WKYC", &defs), None);
        // A callsign the feed does not have.
        assert_eq!(run("19.1", "WOIO", &defs), None);
    }

    #[test]
    fn only_eligible_feed_ids_are_matched() {
        let defs = ota();
        let none = HashSet::new();
        let index = build_epg_name_index(&defs, none.clone());
        assert_eq!(match_channel("5.1", "WEWS-HD", &defs, &none, &index), None);
    }
}
