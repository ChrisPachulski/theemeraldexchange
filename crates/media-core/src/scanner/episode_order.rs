//! Episode group selection, file-name retitling, placeholder replacement, and split-show reconciliation.

use super::*;

/// The TVDB order group ([`crate::episode_group`]) show `show_id`'s
/// episodes are looked up through, when [`reconcile_episode_groups`] chose
/// one for its current match `tmdb_id`.
pub(super) async fn show_episode_group(
    db: &Db,
    show_id: i64,
    tmdb_id: i64,
) -> Result<Option<String>, AppError> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT tmdb_episode_group, tmdb_episode_group_key FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let decided_for = format!("{tmdb_id}:");
    Ok(row.and_then(|(group, key)| {
        group.filter(|_| key.is_some_and(|k| k.starts_with(&decided_for)))
    }))
}

/// Prefix of a `shows.tmdb_episode_group` naming the series' aired-on-TV
/// order ([`crate::episode_group::tv_order_id`]) rather than a TVDB or
/// air-date order. Such a show's files are numbered two ways in one folder:
/// MythBusters' scene files by the TV order (seasons 1-20; "S10E01" is
/// TMDB's 9x1, "Mission Impossible Mask"), its DVD and WEB-DL rips by TMDB's
/// own seasons with the title in the name ("S08E12.Hair.of.the.Dog"). So
/// each row is looked up by its file ([`tv_order_episode`]).
pub(super) const TV_ORDER: &str = "tv:";

/// The episode of a TV order's `episodes` ([`TmdbClient::tv_order_episodes`])
/// a file at local `(season, episode)` is: the one its name titles
/// ([`crate::episode_group::titled_episode`], checked against the year of
/// its "Season YYYY" folder), else the TV order's episode at the slot. None
/// for an untitled file in a season the TV order leaves empty.
fn tv_order_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: Option<&Path>,
    (season, episode): (i64, i64),
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let titled = file.and_then(|f| file_titled_episode(episodes, f, season));
    titled.or_else(|| {
        episodes
            .iter()
            .find(|e| e.season > 0 && (e.season, e.episode) == (season, episode))
    })
}

/// The one episode of `episodes` whose title stands in `file`'s name
/// ([`crate::episode_group::titled_episode`], checked against the year of
/// its "Season YYYY" folder, else against local `season`).
fn file_titled_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: &Path,
    season: i64,
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let name = file.file_name()?.to_str()?;
    let year = file
        .parent()
        .and_then(|p| p.file_name()?.to_str())
        .and_then(crate::show_match::season_dir_number)
        .filter(|y| (1900..=2099).contains(y));
    crate::episode_group::titled_episode(episodes, name, year, season)
}

/// The path of the file the row at `(season, episode)` of `show_id` holds.
async fn slot_path(
    db: &Db,
    show_id: i64,
    (season, episode): (i64, i64),
) -> Result<Option<String>, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season = ? AND e.episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_optional(&db.pool)
    .await?)
}

/// What a row's file name titles in TMDB's own season ([`own_titled_episode`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnMatch<'a> {
    /// The episode the row's air date and still come from.
    pub(super) episode: &'a crate::episode_group::GroupEpisode,
    /// The second episode a file of two holds ("A.and.B").
    pub(super) second: Option<&'a crate::episode_group::GroupEpisode>,
    /// The row's title when it is not the episode's own: the one segment of
    /// a segmented title the file holds, or both episodes' titles.
    pub(super) title: Option<String>,
}

impl OwnMatch<'_> {
    pub(super) fn title(&self) -> Option<String> {
        self.title.clone().or_else(|| self.episode.title.clone())
    }

    pub(super) fn claims(&self, e: &crate::episode_group::GroupEpisode) -> bool {
        self.episode.episode == e.episode || self.second.is_some_and(|s| s.episode == e.episode)
    }
}

/// How a row on TMDB's own season is titled ([`season_titles`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnTitle<'a> {
    /// Its file name titles this episode (or these two) of the season.
    Named(OwnMatch<'a>),
    /// Its name titles nothing, and no row's name claims the slot's episode
    /// or the title the row holds: the slot's episode stands.
    Slot,
    /// Its name titles nothing, and another row's name claims the slot's
    /// episode or the title the row holds: the season's one episode no row
    /// claims, when this is the season's one nameless row, else none.
    Gap(Option<&'a crate::episode_group::GroupEpisode>),
}

/// How each of a season's `rows` (episode, stored title, file) is titled
/// from TMDB's own season `listing`. Files are numbered by Sonarr (TVDB's
/// order) or a disc, and TMDB's own season can order the same episodes
/// another way: "The.Simpsons.S03E03.Bart.the.Murderer" is TMDB's 3x4, and
/// its 3x3 is "When Flanders Failed". A name that titles one episode, or
/// two, decides ([`own_titled_episode`]). A row whose name titles nothing
/// keeps its slot's episode unless another row's name claims it (or the
/// title the row holds): then two rows would show one title, so it takes
/// the one episode of the season no row claims when it is the season's
/// only nameless row, and none otherwise.
fn season_titles<'a>(
    listing: &'a [crate::episode_group::GroupEpisode],
    rows: &[(i64, Option<&str>, &Path)],
    season: i64,
) -> Vec<OwnTitle<'a>> {
    let named: Vec<_> = rows
        .iter()
        .map(|(_, _, file)| own_titled_episode(listing, file, season))
        .collect();
    let claimed =
        |e: &crate::episode_group::GroupEpisode| named.iter().flatten().any(|n| n.claims(e));
    let nameless = named.iter().filter(|n| n.is_none()).count();
    let unclaimed: Vec<_> = listing.iter().filter(|e| !claimed(e)).collect();
    let spare = match unclaimed.as_slice() {
        [only] if nameless == 1 => Some(*only),
        _ => None,
    };
    rows.iter()
        .zip(named.iter())
        .map(|((episode, title, _), name)| match name {
            Some(found) => OwnTitle::Named(found.clone()),
            None if listing.iter().any(|e| {
                claimed(e)
                    && (e.episode == *episode || (title.is_some() && e.title.as_deref() == *title))
            }) =>
            {
                OwnTitle::Gap(spare)
            }
            None => OwnTitle::Slot,
        })
        .collect()
}

/// What [`own_season_lookup`] found for a slot.
pub(super) enum OwnLookup {
    /// The slot's row is titled by this episode.
    Titled(TmdbEpisode),
    /// The slot's row stays untitled ([`OwnTitle::Gap`] with no spare).
    Untitled,
    /// The slot's own TMDB episode stands.
    Slot,
}

/// The [`season_titles`] title of the row at local `(season, episode)` of a
/// show on TMDB's own seasons, or a split show's chained season
/// ([`chain_season`]), its file being the slot's row's file, or `file` for
/// a slot no row holds yet. `Slot` when there is no file or show row, or on
/// any TMDB failure.
pub(super) async fn own_season_lookup(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    (season, episode): (i64, i64),
    file: Option<&str>,
) -> Result<OwnLookup, AppError> {
    let chain: Option<Option<String>> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?;
    let Some(chain) = chain else {
        return Ok(OwnLookup::Slot);
    };
    let (series, listed) = chain_season(chain.as_deref(), tmdb_id, season);
    let mut held: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT e.episode, e.title, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season = ? AND e.episode >= 1",
    )
    .bind(show_id)
    .bind(season)
    .fetch_all(&db.pool)
    .await?;
    if !held.iter().any(|(n, _, _)| *n == episode) {
        let Some(file) = file else {
            return Ok(OwnLookup::Slot);
        };
        held.push((episode, None, file.to_string()));
    }
    let TmdbFetch::Found(listing) = tmdb.season_episodes(series, listed).await else {
        return Ok(OwnLookup::Slot);
    };
    let rows: Vec<_> = held
        .iter()
        .map(|(n, title, path)| (*n, title.as_deref(), Path::new(path.as_str())))
        .collect();
    let titles = season_titles(&listing, &rows, listed);
    let at = rows.iter().position(|(n, _, _)| *n == episode);
    Ok(match at.map(|i| &titles[i]) {
        Some(OwnTitle::Named(m)) => OwnLookup::Titled(TmdbEpisode {
            title: m.title(),
            air_date: m.episode.air_date.clone(),
        }),
        Some(OwnTitle::Gap(Some(e))) => OwnLookup::Titled(TmdbEpisode {
            title: e.title.clone(),
            air_date: e.air_date.clone(),
        }),
        Some(OwnTitle::Gap(None)) => OwnLookup::Untitled,
        Some(OwnTitle::Slot) | None => OwnLookup::Slot,
    })
}

/// The TMDB `(series, season)` that local `season` of a show matched to
/// `tmdb_id` is listed at: through its stored split chain `chain`
/// ([`crate::tmdb_split`]) when it has one for this match, else the local
/// season on `tmdb_id`. Bob the Builder's season 19 is 44396's season 1.
fn chain_season(chain: Option<&str>, tmdb_id: i64, season: i64) -> (i64, i64) {
    chain
        .and_then(|s| serde_json::from_str::<SplitChain>(s).ok())
        .filter(|c| c.contains(tmdb_id))
        .and_then(|c| c.map(season, 1))
        .map_or((tmdb_id, season), |(id, s, _)| (id, s))
}

/// What a file of TMDB's own season `season` titles in its name, read only
/// after its season marker ([`filename::after_marker`]), where a release
/// names the episode: before it stands the show's name, which can be an
/// episode's title too. In order:
/// 1. two titles joined by "and" or "&", each the whole title of another
///    episode ("The.Algaes.Always.Greener.and.Spongeguard.on.Duty"): both,
///    titled "A / B" ([`paired_episodes`]);
/// 2. a title that stands in the name ([`file_titled_episode`]);
/// 3. a title that is the whole name before the first release token,
///    however short ("S01E08 - Justice Bluray-1080p"), "&" read as "and"
///    ([`whole_name_episode`]);
/// 4. one segment of a title split on " / ", " & " or " and " that is the
///    whole name ("Shell Shocked" of "Shell Shocked / Chum Bucket Supreme";
///    [`segment_episode`]).
///
/// Each must be the only episode of the season that fits. A file of two
/// episodes by number ("Arthur.S01E09-E10.Arthurs.Pet.Business.and.D.W.the.
/// Copycat") is not read: the title it matches can be its second one.
pub(super) fn own_titled_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    file: &Path,
    season: i64,
) -> Option<OwnMatch<'a>> {
    let name = file.file_name()?.to_str()?;
    let tail = filename::after_marker(name)?;
    if numbered_range(tail) {
        return None;
    }
    let lead = lead_words(tail);
    if let Some(pair) = paired_episodes(episodes, &lead) {
        return Some(pair);
    }
    let year = file
        .parent()
        .and_then(|p| p.file_name()?.to_str())
        .and_then(crate::show_match::season_dir_number)
        .filter(|y| (1900..=2099).contains(y));
    let only = |episode| OwnMatch {
        episode,
        second: None,
        title: None,
    };
    crate::episode_group::titled_episode(episodes, tail, year, season)
        .map(only)
        .or_else(|| whole_name_episode(episodes, &lead).map(only))
        .or_else(|| segment_episode(episodes, &lead))
}

/// Whether a name's tail after its season marker opens with a second
/// episode number ("-E10", ".E10", "E06", "-02"): a file of two episodes,
/// whose title can be its second one's ("Bob.the.Builder-S21E01-02-A-mazing.
/// Maze.+.Grand.Marshal.Bob").
fn numbered_range(tail: &str) -> bool {
    past_range(tail).is_some()
}

/// A [`numbered_range`] tail past its second episode number.
pub(crate) fn past_range(tail: &str) -> Option<&str> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:(?:[ ._-]*[eE]\d+)+|-\d+)(?:[ ._-]|$)").expect("range pattern")
    });
    RE.find(tail).map(|m| &tail[m.end()..])
}

/// The words of a name's tail before its first release token
/// ([`release_token`]; " - Justice Bluray-1080p.mkv": "Justice"),
/// separators dropped.
pub(crate) fn lead_words(tail: &str) -> Vec<&str> {
    tail.split(|c: char| c.is_whitespace() || c == '.' || c == '_')
        .map(|w| w.trim_matches('-'))
        .filter(|w| !w.is_empty())
        .take_while(|w| !release_token(w))
        .collect()
}

/// A word that starts a release's quality, source, codec, audio or
/// container tags, never an episode's title: "1080p", "Bluray-1080p",
/// "WEB-DL", "AMZN", "x265", "AAC5", "REPACK", "mkv".
pub(crate) fn release_token(word: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:\d{3,4}[pi]|\d{3,4}x\d{3,4}|[xh]26[45]|hevc|avc|xvid|divx|av1|10bit",
            r"|(?:blu-?ray|bd|br|web|hdtv|sdtv|pdtv|dvd|tv)(?:-?(?:rip|dl|\d{3,4}p))+",
            r"|web|bluray|blu-ray|webdl|web-dl",
            r"|amzn|dsnp|nf|hmax|hulu|pmtp|skst|cws|atvp|pcok|repack\d?|proper|multi",
            r"|sdtv|hdtv|pdtv|dvd|dvdr|raw-hd|webrip|dsr|dsrip|tvrip|hdrip|upscaled",
            r"|ita|eng|ger|german|french|truefrench|vostfr|dual|dubbed|subbed",
            r"|(?:aac|ddp|dd\+?|e?ac-?3|dts|truehd|atmos|flac|opus)[\d+]*|remux|internal",
            r"|mkv|mp4|avi|m4v)$",
        ))
        .expect("release token pattern")
    });
    RE.is_match(word)
}

/// A title or name as one run of lowercase letters and digits, its " / "
/// and "&" read as "and": "Blood & Circulation" and "Blood.and.Circulation"
/// are both "bloodandcirculation", "Roz's" and "Rozs" both "rozs".
pub(crate) fn run_key(s: &str) -> String {
    static SEPARATOR: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\s/\s|&").expect("separator pattern"));
    crate::tmdb_split::normalized_name(&SEPARATOR.replace_all(s, " and ")).replace(' ', "")
}

/// The one episode whose whole title ([`run_key`]) is the name's `lead`
/// words, however short: "S01E08 - Justice Bluray-1080p" for "Justice",
/// "Blood.and.Circulation" for "Blood & Circulation".
fn whole_name_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<&'a crate::episode_group::GroupEpisode> {
    let lead = run_key(&lead.join(" "));
    if lead.is_empty() {
        return None;
    }
    let mut hits = episodes
        .iter()
        .filter(|e| e.title.as_deref().map(run_key).as_deref() == Some(lead.as_str()));
    match (hits.next(), hits.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The one episode one of whose title segments (split on " / ", " & " or
/// " and ") is the name's whole `lead` ([`run_key`]). Split on " / ", the
/// title holds several shorts and the row is titled by the one it holds
/// ("S07E01 - Shell Shocked WEBRip": "Shell Shocked" of "Shell Shocked /
/// Chum Bucket Supreme"); split otherwise it is one episode and keeps its
/// whole title ("Octonauts.S04E02.The.Hidden.Lake": "Octonauts and the
/// Hidden Lake"). A name holding more than the segment
/// ("Oceans.3.and.a.Half") is not one segment.
fn segment_episode<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<OwnMatch<'a>> {
    static SPLIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s+(?:&|and)\s+").expect("segment pattern")
    });
    let lead = run_key(&lead.join(" "));
    if lead.is_empty() {
        return None;
    }
    let mut hits = episodes.iter().filter_map(|e| {
        let title = e.title.as_deref()?;
        let shorts: Vec<&str> = title.split(" / ").map(str::trim).collect();
        if shorts.len() > 1
            && let Some(short) = shorts.iter().find(|s| run_key(s) == lead)
        {
            return Some((e, Some(short.to_string())));
        }
        let parts: Vec<&str> = shorts.iter().flat_map(|s| SPLIT.split(s)).collect();
        (parts.len() > 1 && parts.iter().any(|p| run_key(p) == lead)).then_some((e, None))
    });
    match (hits.next(), hits.next()) {
        (Some((episode, title)), None) => Some(OwnMatch {
            episode,
            second: None,
            title,
        }),
        _ => None,
    }
}

/// Two episodes a name's `lead` words join with "and" or "&", each part
/// the whole title of one episode of the season (spelled run together, as
/// "Spongeguard" for "SpongeGuard"), titled "A / B" in the name's order.
/// None unless exactly one split gives two such episodes.
fn paired_episodes<'a>(
    episodes: &'a [crate::episode_group::GroupEpisode],
    lead: &[&str],
) -> Option<OwnMatch<'a>> {
    let titled = |part: &[&str]| {
        let part = run_key(&part.join(" "));
        if part.is_empty() {
            return None;
        }
        let mut hits = episodes
            .iter()
            .filter(|e| e.title.as_deref().map(run_key).as_deref() == Some(part.as_str()));
        match (hits.next(), hits.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    };
    let mut pairs = lead
        .iter()
        .enumerate()
        .filter(|(_, w)| w.eq_ignore_ascii_case("and") || **w == "&")
        .filter_map(|(i, _)| {
            let first = titled(&lead[..i])?;
            let second = titled(&lead[i + 1..])?;
            (first.episode != second.episode).then_some((first, second))
        });
    let (first, second) = match (pairs.next(), pairs.next()) {
        (Some(only), None) => only,
        _ => return None,
    };
    Some(OwnMatch {
        episode: first,
        second: Some(second),
        title: Some(format!(
            "{} / {}",
            first.title.as_deref().unwrap_or_default(),
            second.title.as_deref().unwrap_or_default()
        )),
    })
}

/// A TMDB title that names no episode: empty, a bare number ("12", "#3",
/// "1.05"), a numbered stand-in ("Episode 3", "Ep. 4", "Week 2", "Folge
/// 12", "Épisode 5", "Chapter 7", "Part 2"), or "TBA".
pub(crate) fn placeholder_title(title: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)^(?:(?:episode|episodio|episódio|épisode|ep|folge|aflevering|afsnit",
            r"|avsnitt|jakso|odcinek|epizod[ae]?|cap[ií]tulo|chapter|week|part)\.?\s*)?",
            r"#?\s*\d+(?:[.x]\d+)?$|^(?:tba|tbd|untitled)$",
            r"|^(?:episode|part|chapter|week)\s+(?:one|two|three|four|five|six|seven|eight",
            r"|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen",
            r"|eighteen|nineteen|twenty)$",
        ))
        .expect("placeholder title pattern")
    });
    let title = title.trim();
    title.is_empty() || RE.is_match(title)
}

/// The episode title a file's name carries past its season marker, before
/// its first release token ([`release_token`]) or "[" tag: "Silo -
/// S03E01 - Who Are You WEBDL-1080p.mkv" carries "Who Are You",
/// "Dora.the.Explorer.S02E01.The.Big.Storm.576p.mkv" "The Big Storm". A
/// name with spaces keeps its punctuation ("Operation - C.A.M.P."); a
/// dotted one is read word by word, a run of single letters read back as
/// one ("Operation.A.R.C.H.I.V.E": "Operation A.R.C.H.I.V.E."). A word whose
/// part before a "-" is a release token ends the title too ("x264-GRP",
/// "1080p-AMZN"). None for a name of two episodes by number ("S01E18-E19",
/// "S08E01-02"), one with no title, or a placeholder ([`placeholder_title`]).
pub(crate) fn name_title(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    let tail = filename::after_marker(name)?;
    let tail = match tail.rsplit_once('.') {
        Some((stem, ext)) if VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) => stem,
        _ => tail,
    };
    // A file of two episodes is titled by the whole name past its second
    // number: "A-mazing Maze + Grand Marshal Bob".
    let tail = past_range(tail).unwrap_or(tail);
    let spaced = tail.contains(' ');
    let words: Vec<&str> = if spaced {
        tail.split_whitespace().collect()
    } else {
        tail.split(['.', '_']).filter(|w| !w.is_empty()).collect()
    };
    let ends = |w: &str| {
        w.starts_with('[')
            || release_token(w.trim_matches('-'))
            || w.split_once('-')
                .is_some_and(|(head, _)| release_token(head))
    };
    let lead: Vec<&str> = words.into_iter().take_while(|w| !ends(w)).collect();
    let letter = |w: &str| w.len() == 1 && w.chars().all(char::is_alphabetic);
    let mut parts: Vec<String> = Vec::new();
    for (i, word) in lead.iter().enumerate() {
        let run = !spaced && letter(word);
        let joins = run && i > 0 && letter(lead[i - 1]);
        let next_letter = lead.get(i + 1).is_some_and(|w| letter(w));
        match parts.last_mut() {
            Some(last) if joins => last.push_str(&format!("{word}.")),
            _ if run && next_letter => parts.push(format!("{word}.")),
            _ => parts.push((*word).to_string()),
        }
    }
    let title = parts.join(" ");
    let title = title.trim_matches([' ', '-', '_']);
    (title.chars().any(char::is_alphabetic) && !placeholder_title(title)).then(|| title.to_string())
}

/// The title a row on `file` shows for TMDB's `title`: TMDB's, unless it
/// names no episode ([`placeholder_title`]: none, "Episode 3") and the
/// file's name carries one ([`name_title`]).
pub(super) fn shown_title(title: Option<&str>, file: &Path) -> Option<String> {
    match title {
        Some(t) if !placeholder_title(t) => Some(t.to_string()),
        _ => name_title(file).or_else(|| title.map(str::to_string)),
    }
}

/// Every row whose title names no episode ([`placeholder_title`]: none,
/// "Episode 3", "Week 2") takes the title its file's name carries
/// ([`name_title`]), on any show, order or season. No TMDB request;
/// returns the rows re-titled.
pub async fn title_placeholders_by_name(db: &Db) -> Result<usize, AppError> {
    let rows: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT e.id, e.title, m.path FROM episodes e JOIN media_files m ON m.id = e.file_id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut titled = 0;
    for (id, title, path) in rows {
        if title.as_deref().is_some_and(|t| !placeholder_title(t)) {
            continue;
        }
        let Some(named) = name_title(Path::new(&path)) else {
            continue;
        };
        sqlx::query("UPDATE episodes SET title = ? WHERE id = ?")
            .bind(&named)
            .bind(id)
            .execute(&db.pool)
            .await?;
        titled += 1;
    }
    Ok(titled)
}

/// [`lookup_episode`] for a show numbered by its TV order `group`
/// ([`TV_ORDER`]): the [`tv_order_episode`] of the file the slot's row
/// holds (or `file`, for a slot no row holds yet), whose name and air date
/// ride in the group document; else TMDB's own episode at the slot.
pub(super) async fn tv_order_lookup(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id, group): (i64, i64, &str),
    (season, episode): (i64, i64),
    file: Option<&str>,
) -> Result<TmdbFetch<TmdbEpisode>, AppError> {
    let episodes = match tmdb.tv_order_episodes(group).await {
        TmdbFetch::Found(episodes) => episodes,
        TmdbFetch::DefinitiveMiss => Vec::new(),
        TmdbFetch::Transient => return Ok(TmdbFetch::Transient),
    };
    let held = slot_path(db, show_id, (season, episode)).await?;
    let path = held.as_deref().or(file).map(Path::new);
    if let Some(found) = tv_order_episode(&episodes, path, (season, episode)) {
        return Ok(group_episode(
            std::slice::from_ref(found),
            found.season,
            found.episode,
        ));
    }
    let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
    Ok(tmdb.episode(id, s, e).await)
}

/// Episode `(season, episode)` of a group's episodes: a definitive miss
/// when the group lacks it or knows neither its name nor its air date.
pub(super) fn group_episode(
    episodes: &[crate::episode_group::GroupEpisode],
    season: i64,
    episode: i64,
) -> TmdbFetch<TmdbEpisode> {
    match episodes
        .iter()
        .find(|e| (e.season, e.episode) == (season, episode))
    {
        Some(e) if e.title.is_some() || e.air_date.is_some() => TmdbFetch::Found(TmdbEpisode {
            title: e.title.clone(),
            air_date: e.air_date.clone(),
        }),
        _ => TmdbFetch::DefinitiveMiss,
    }
}

/// Store a re-fetched episode over what the row had: a found episode clears
/// its negcache; a miss (`None`) clears the stale title and stamps it.
async fn store_reenriched_episode(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
    found: Option<&TmdbEpisode>,
) -> Result<(), AppError> {
    match found {
        Some(ep) => {
            sqlx::query(
                "UPDATE episodes SET title = ?, air_date = ?, tmdb_lookup_attempts = 0, \
                 tmdb_lookup_failed_at = NULL WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(&ep.title)
            .bind(&ep.air_date)
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE episodes SET title = NULL, air_date = NULL \
                 WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .execute(&db.pool)
            .await?;
            record_episode_lookup_failure(db, show_id, season, episode).await?;
        }
    }
    Ok(())
}

/// Version of the episode-order rule ([`reconcile_episode_groups`]), the
/// last part of `tmdb_episode_group_key`. Bump it when the rule changes and
/// the next scan re-decides every show once.
///
/// 1 (keys without a version): TMDB's own seasons, else the TVDB order.
/// 2: else another air-date group that only extends TMDB's own numbering.
/// 3: else the series' one TV order ([`TV_ORDER`]) when the local seasons
///    run past TMDB's own and only the TV order has them.
/// 4: on TMDB's own seasons, a row whose file name titles another episode
///    of its season takes that episode's title and air date
///    ([`retitle_by_name`]); bumping re-titles every show once.
/// 5: a nameless row holding a title another row of its season claims by
///    name takes the season's one unclaimed episode when it is the only
///    nameless row, else is left untitled ([`season_titles`]).
/// 6: such a row's TMDB episode is stored (`episodes.tmdb_episode`), so its
///    still is that episode's, not the slot's.
/// 7: a name can also title two episodes ("A.and.B"), a short title that is
///    its whole name, or one segment of a segmented title
///    ([`own_titled_episode`]).
/// 8: the key also carries the sum of the show's rows' file ids, so a
///    renamed or replaced file re-decides its show; a row its name does not
///    title and whose title names no episode ("Episode 3", none) takes its
///    slot's current TMDB title, and one whose title no TMDB episode of the
///    season has (left from another series: "The Seven Deadly Sins" kept
///    "Four Knights of the Apocalypse" titles) its name's; a TMDB title
///    that names no episode gives way to the file name's ([`shown_title`]);
///    "DVD", "SDTV", "HDTV" and language tags end a name's title
///    ([`release_token`]).
const EPISODE_ORDER_RULE: i64 = 8;

/// What one [`reconcile_episode_groups`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GroupReconcileReport {
    /// Shows whose episode order was (re)decided this pass.
    pub checked: usize,
    /// Shows whose order changed and whose episodes were re-enriched.
    pub regrouped: usize,
    /// Episode rows re-enriched through a changed order.
    pub episodes: usize,
    /// Rows on TMDB's own seasons re-titled by their file name.
    pub named: usize,
    /// Nameless rows whose title another row claims by name, given the
    /// season's one unclaimed episode.
    pub filled: usize,
    /// Nameless rows whose title another row claims by name, left untitled.
    pub cleared: usize,
    /// Rows no name titles whose placeholder title (or none) gave way to
    /// their slot's TMDB title or their name's, and rows whose title no
    /// TMDB episode of their season has that took their name's.
    pub refreshed: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
}

/// Re-title the regular-season rows of a show on TMDB's own seasons by
/// [`season_titles`]: a row whose file name titles an episode of its
/// season other than the stored one takes that episode's title and air
/// date, keeping its slot, file and watch state; a nameless row holding a
/// title another row claims takes the season's spare episode, or is left
/// untitled (and stamped, so the backfill's slot lookup asks the same rule).
/// The TMDB episode a row's title came from goes to `episodes.tmdb_episode`
/// (NULL for the slot's own), which the gateway's stills route reads.
/// Counts go to `report`; false on a transient failure (rows done so far
/// keep their new values).
async fn retitle_by_name(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    report: &mut GroupReconcileReport,
) -> Result<bool, AppError> {
    type NamedRow = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
    );
    let rows: Vec<NamedRow> = sqlx::query_as(
        "SELECT e.season, e.episode, e.title, e.air_date, e.tmdb_episode, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season >= 1 AND e.episode >= 1 ORDER BY e.season, e.episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let chain: Option<String> =
        sqlx::query_scalar("SELECT tmdb_split_chain FROM shows WHERE id = ?")
            .bind(show_id)
            .fetch_optional(&db.pool)
            .await?
            .flatten();
    for chunk in rows.chunk_by(|a, b| a.0 == b.0) {
        let season = chunk[0].0;
        let (series, listed) = chain_season(chain.as_deref(), tmdb_id, season);
        let listing = match tmdb.season_episodes(series, listed).await {
            TmdbFetch::Found(episodes) => episodes,
            TmdbFetch::DefinitiveMiss => Vec::new(),
            TmdbFetch::Transient => return Ok(false),
        };
        let held: Vec<_> = chunk
            .iter()
            .map(|(_, n, title, _, _, path)| (*n, title.as_deref(), Path::new(path.as_str())))
            .collect();
        let titles = season_titles(&listing, &held, listed);
        // The gateway's stills remap reads a row's TMDB episode on the
        // show's own entry and season only, not a chained one.
        let own = (series, listed) == (tmdb_id, season);
        for ((_, episode, title, air_date, pinned, path), decided) in chunk.iter().zip(titles) {
            let (found, named_title) = match &decided {
                OwnTitle::Named(m) => (Some(m.episode), m.title()),
                OwnTitle::Gap(Some(e)) => (Some(*e), e.title.clone()),
                OwnTitle::Gap(None) | OwnTitle::Slot => (None, None),
            };
            let matched = found.map(|e| e.tmdb_episode).filter(|_| own);
            if matched != *pinned {
                sqlx::query(
                    "UPDATE episodes SET tmdb_episode = ? \
                     WHERE show_id = ? AND season = ? AND episode = ?",
                )
                .bind(matched)
                .bind(show_id)
                .bind(season)
                .bind(episode)
                .execute(&db.pool)
                .await?;
            }
            let file = Path::new(path.as_str());
            // A title none of the season's TMDB episodes has (one left from
            // another series' match) gives way to the file name's.
            let unknown = |t: &str| {
                !listing
                    .iter()
                    .any(|e| e.title.as_deref().is_some_and(|l| run_key(l) == run_key(t)))
            };
            if matches!(decided, OwnTitle::Slot)
                && let Some(stored) = title.as_deref()
                && !placeholder_title(stored)
                && unknown(stored)
            {
                if let Some(named) = name_title(file).filter(|n| n != stored) {
                    let ep = TmdbEpisode {
                        title: Some(named),
                        air_date: air_date.clone(),
                    };
                    store_reenriched_episode(db, show_id, season, *episode, Some(&ep)).await?;
                    report.refreshed += 1;
                }
                continue;
            }
            let (count, found) = match decided {
                OwnTitle::Named(_) => (&mut report.named, found),
                OwnTitle::Gap(Some(_)) => (&mut report.filled, found),
                OwnTitle::Gap(None) => (&mut report.cleared, None),
                OwnTitle::Slot if title.as_deref().is_none_or(placeholder_title) => {
                    match listing.iter().find(|e| e.episode == *episode) {
                        Some(slot) => (&mut report.refreshed, Some(slot)),
                        None => continue,
                    }
                }
                OwnTitle::Slot => continue,
            };
            let named_title = match decided {
                OwnTitle::Slot => found.and_then(|e| e.title.clone()),
                _ => named_title,
            };
            let ep = match found {
                Some(e) => Some(TmdbEpisode {
                    title: shown_title(named_title.as_deref(), file),
                    air_date: e.air_date.clone(),
                }),
                None => name_title(file).map(|t| TmdbEpisode {
                    title: Some(t),
                    air_date: None,
                }),
            };
            let now = ep.as_ref().map(|e| (&e.title, &e.air_date));
            if now.unwrap_or((&None, &None)) == (title, air_date) {
                continue;
            }
            store_reenriched_episode(db, show_id, season, *episode, ep.as_ref()).await?;
            *count += 1;
        }
    }
    Ok(true)
}

/// Post-scan pass for TVDB-ordered shows ([`crate::episode_group`]). A
/// matched show whose `tmdb_episode_group_key`
/// ("<tmdb_id>:<max season>:<regular rows>:r<rule>") is stale or unset gets its
/// order decided: TMDB's own seasons when they fit the local rows (each
/// local season's highest episode is within that TMDB season), else the
/// series' TVDB order when that fits them, else its one other air-date
/// group that fits them and agrees with TMDB's own numbering (every season
/// TMDB has is that season, and every titled row maps to its own TMDB
/// slot: Dragon Ball's "Toei's Official Divisions"), else its one TV order
/// when the local seasons run past TMDB's own last one and the TV order has
/// them all (MythBusters' scene seasons 17-20; [`TV_ORDER`]), else none.
/// On TMDB's own seasons, the rows whose file names title another episode
/// of their season are re-titled by name ([`retitle_by_name`]). A split
/// show gets no order decided and is re-titled on its chained seasons.
/// When the decision differs from the stored one, every regular-season
/// episode's title and air date is re-fetched through it (the old ones came
/// from the wrong numbering, or were misses), then key and group are stored. A transient
/// TMDB failure stores nothing, so the next pass retries. Steady state is
/// zero TMDB requests.
pub async fn reconcile_episode_groups(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<GroupReconcileReport, AppError> {
    let mut report = GroupReconcileReport::default();
    // Keyless: nothing can be decided, and nothing is stamped.
    if tmdb.api_key.is_none() {
        return Ok(report);
    }
    type GroupRow = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
    );
    let rows: Vec<GroupRow> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.tmdb_episode_group_key, s.tmdb_episode_group, \
         s.tmdb_split_chain, MAX(e.season), COUNT(*), SUM(e.file_id) \
         FROM shows s JOIN episodes e ON e.show_id = s.id \
         WHERE s.tmdb_id IS NOT NULL \
         AND e.season >= 1 AND e.episode >= 1 GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await?;
    // The series whose season listings to forget before the next show: one
    // show's at a time, not the library's (OOM-killed at 768 MiB, 2026-11-29).
    let mut done_with: Vec<i64> = Vec::new();
    for (show_id, tmdb_id, stored_key, stored_group, chain, max_season, count, files) in rows {
        for id in done_with.drain(..) {
            tmdb.forget_seasons(id);
        }
        let key = format!("{tmdb_id}:{max_season}:{count}:{files}:r{EPISODE_ORDER_RULE}");
        if stored_key.as_deref() == Some(key.as_str()) {
            continue;
        }
        // A split show's seasons are its chain's ([`chain_season`]), never
        // a group's: it is only re-titled by name.
        let chain = chain
            .as_deref()
            .and_then(|s| serde_json::from_str::<SplitChain>(s).ok())
            .filter(|c| c.contains(tmdb_id));
        done_with.push(tmdb_id);
        done_with.extend(chain.iter().flat_map(|c| c.links.iter().map(|l| l.tmdb_id)));
        let chained = chain.is_some();
        report.checked += 1;
        let numbered: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT season, MAX(episode) FROM episodes \
             WHERE show_id = ? AND season > 0 AND episode > 0 GROUP BY season",
        )
        .bind(show_id)
        .fetch_all(&db.pool)
        .await?;
        let fits = |counts: &[(i64, i64)]| {
            numbered
                .iter()
                .all(|(s, max)| counts.iter().any(|(cs, count)| cs == s && count >= max))
        };
        let own = if chained {
            Vec::new()
        } else {
            match tmdb.own_seasons(tmdb_id).await {
                TmdbFetch::Found(own) => own,
                TmdbFetch::DefinitiveMiss => Vec::new(),
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            }
        };
        let group_fits = |episodes: &[crate::episode_group::GroupEpisode]| {
            let mut counts: Vec<(i64, i64)> = Vec::new();
            for e in episodes {
                match counts.iter_mut().find(|(s, _)| *s == e.season) {
                    Some((_, max)) => *max = (*max).max(e.episode),
                    None => counts.push((e.season, e.episode)),
                }
            }
            fits(&counts)
        };
        let group = if chained || fits(&own) {
            None
        } else {
            let tvdb = match tmdb.tvdb_order(tmdb_id).await {
                TmdbFetch::Found(Some((group, episodes))) => {
                    group_fits(&episodes).then_some((group, episodes))
                }
                TmdbFetch::Found(None) | TmdbFetch::DefinitiveMiss => None,
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            };
            match tvdb {
                Some(group) => Some(group),
                // No TVDB order fits: another air-date group, only where it
                // agrees with TMDB's own numbering, so it can only fill
                // slots TMDB's own seasons have none for.
                None => match tmdb.other_orders(tmdb_id).await {
                    TmdbFetch::Found(orders) => {
                        let titled: Vec<(i64, i64)> = sqlx::query_as(
                            "SELECT season, episode FROM episodes WHERE show_id = ? \
                             AND season >= 1 AND episode >= 1 AND title IS NOT NULL",
                        )
                        .bind(show_id)
                        .fetch_all(&db.pool)
                        .await?;
                        let own_seasons: Vec<i64> = own.iter().map(|(s, _)| *s).collect();
                        let mut agreeing = orders.into_iter().filter(|(_, episodes)| {
                            group_fits(episodes)
                                && crate::episode_group::keeps_own_seasons(episodes, &own_seasons)
                                && !titled.is_empty()
                                && titled.iter().all(|&(s, e)| {
                                    episodes.iter().any(|g| {
                                        (g.season, g.episode) == (s, e)
                                            && (g.tmdb_season, g.tmdb_episode) == (s, e)
                                    })
                                })
                        });
                        match (agreeing.next(), agreeing.next()) {
                            (Some(only), None) => Some(only),
                            _ => None,
                        }
                    }
                    TmdbFetch::DefinitiveMiss => None,
                    TmdbFetch::Transient => {
                        report.transient += 1;
                        continue;
                    }
                },
            }
        };
        // Nothing else fits: the TV order, when the files number seasons
        // past TMDB's own last one and only the TV order has them
        // (MythBusters: 20 against 16). A network's re-cut of the same
        // seasons does not count ("BBC Three (UK)" for Family Guy, "TBS"
        // for American Dad: as many seasons as TMDB's own, or fewer). Its
        // episodes include the specials group, for the files whose names
        // title them.
        let group = match group {
            None if !chained && !fits(&own) => match tmdb.tv_order(tmdb_id).await {
                TmdbFetch::Found(Some((id, episodes))) => {
                    let local = numbered.iter().map(|(s, _)| *s).max().unwrap_or(0);
                    let past_own = own.iter().all(|(s, _)| *s < local);
                    let tv_has = episodes.iter().any(|e| e.season >= local);
                    (past_own && tv_has).then(|| (format!("{TV_ORDER}{id}"), episodes))
                }
                TmdbFetch::Found(None) | TmdbFetch::DefinitiveMiss => None,
                TmdbFetch::Transient => {
                    report.transient += 1;
                    continue;
                }
            },
            group => group,
        };
        let group_id = group.as_ref().map(|(id, _)| id.clone());
        if group_id != stored_group {
            let done = match &group {
                Some((id, episodes)) if id.starts_with(TV_ORDER) => {
                    reenrich_tv_order(db, tmdb, (show_id, tmdb_id), episodes).await?
                }
                Some((_, episodes)) => {
                    let rows: Vec<(i64, i64)> = sqlx::query_as(
                        "SELECT season, episode FROM episodes \
                         WHERE show_id = ? AND season >= 1 AND episode >= 1",
                    )
                    .bind(show_id)
                    .fetch_all(&db.pool)
                    .await?;
                    for &(season, episode) in &rows {
                        let found = match group_episode(episodes, season, episode) {
                            TmdbFetch::Found(ep) => Some(ep),
                            _ => None,
                        };
                        store_reenriched_episode(db, show_id, season, episode, found.as_ref())
                            .await?;
                    }
                    Some(rows.len())
                }
                None => reenrich_show_episodes(db, tmdb, show_id, tmdb_id, None).await?,
            };
            let Some(n) = done else {
                report.transient += 1;
                continue;
            };
            report.regrouped += 1;
            report.episodes += n;
            tracing::info!(
                target: "media_core::scanner",
                show_id,
                tmdb_id,
                group = group_id.as_deref().unwrap_or("none"),
                episodes = n,
                "episode order: metadata re-enriched through the show's TVDB order"
            );
        }
        if group_id.is_none() && !retitle_by_name(db, tmdb, (show_id, tmdb_id), &mut report).await?
        {
            report.transient += 1;
            continue;
        }
        if group_id.is_some() {
            // A TVDB-ordered show's stills come from its group, not a row.
            sqlx::query(
                "UPDATE episodes SET tmdb_episode = NULL \
                 WHERE show_id = ? AND tmdb_episode IS NOT NULL",
            )
            .bind(show_id)
            .execute(&db.pool)
            .await?;
        }
        sqlx::query(
            "UPDATE shows SET tmdb_episode_group_key = ?, tmdb_episode_group = ? WHERE id = ?",
        )
        .bind(&key)
        .bind(&group_id)
        .bind(show_id)
        .execute(&db.pool)
        .await?;
    }
    for id in done_with {
        tmdb.forget_seasons(id);
    }
    Ok(report)
}

/// What one [`reconcile_split_shows`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SplitReconcileReport {
    /// Shows whose chain was (re)decided this pass.
    pub checked: usize,
    /// Shows whose chain changed and whose episodes were re-enriched.
    pub rechained: usize,
    /// Episode rows re-enriched through a changed chain.
    pub episodes: usize,
    /// Shows left for the next pass by a transient TMDB failure.
    pub transient: usize,
}

/// One matched show's split-pass state: `(id, tmdb_id, tvdb_id,
/// tmdb_split_key, tmdb_split_chain, max local season)`.
type SplitRow = (i64, i64, Option<i64>, Option<String>, Option<String>, i64);

/// Post-scan pass for split TMDB shows ([`crate::tmdb_split`]). A matched
/// show whose `tmdb_split_key` ("<tmdb_id>:<max local season>") is stale or
/// unset gets its chain decided; when the chain differs from the stored one,
/// every regular-season episode's title and air date is re-fetched through
/// it (the old ones came from the wrong entry), then key and chain are
/// stored. A transient TMDB failure stores nothing, so the next pass retries.
/// Steady state is zero TMDB requests; a new season costs one.
///
/// This is what repairs an existing library on deploy without a rescan: the
/// boot scan runs it, and the 0018 columns start NULL for every show.
pub async fn reconcile_split_shows(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<SplitReconcileReport, AppError> {
    let mut report = SplitReconcileReport::default();
    // Keyless: nothing can be decided, and nothing is stamped.
    if tmdb.api_key.is_none() {
        return Ok(report);
    }
    let rows: Vec<SplitRow> = sqlx::query_as(
        "SELECT s.id, s.tmdb_id, s.tvdb_id, s.tmdb_split_key, s.tmdb_split_chain, \
         MAX(e.season) FROM shows s JOIN episodes e ON e.show_id = s.id \
         WHERE s.tmdb_id IS NOT NULL GROUP BY s.id",
    )
    .fetch_all(&db.pool)
    .await?;
    for (show_id, tmdb_id, tvdb_id, stored_key, stored_chain, max_season) in rows {
        let key = format!("{tmdb_id}:{max_season}");
        if stored_key.as_deref() == Some(key.as_str()) {
            continue;
        }
        report.checked += 1;
        let chain = match tmdb.split_chain(tmdb_id, tvdb_id, max_season).await {
            TmdbFetch::Found(chain) => chain,
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => {
                report.transient += 1;
                continue;
            }
        };
        let chain_json = chain
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| AppError::Internal(format!("serialize split chain: {e}")))?;
        if chain_json != stored_chain {
            match reenrich_show_episodes(db, tmdb, show_id, tmdb_id, chain.as_ref()).await? {
                Some(n) => {
                    report.rechained += 1;
                    report.episodes += n;
                    tracing::info!(
                        target: "media_core::scanner",
                        show_id,
                        tmdb_id,
                        chain = chain_json.as_deref().unwrap_or("none"),
                        episodes = n,
                        "split show: episode metadata re-enriched through its TMDB chain"
                    );
                }
                None => {
                    report.transient += 1;
                    continue;
                }
            }
        }
        sqlx::query("UPDATE shows SET tmdb_split_key = ?, tmdb_split_chain = ? WHERE id = ?")
            .bind(&key)
            .bind(&chain_json)
            .bind(show_id)
            .execute(&db.pool)
            .await?;
    }
    Ok(report)
}

/// Re-fetch title and air date for every regular-season episode of a show
/// numbered by its TV order ([`TV_ORDER`]): each row's [`tv_order_episode`]
/// by its file, else TMDB's own episode at the slot, overwriting what is
/// stored as [`reenrich_show_episodes`] does. `None` on a transient failure.
async fn reenrich_tv_order(
    db: &Db,
    tmdb: &TmdbClient,
    (show_id, tmdb_id): (i64, i64),
    episodes: &[crate::episode_group::GroupEpisode],
) -> Result<Option<usize>, AppError> {
    let rows: Vec<(i64, i64, String)> = sqlx::query_as(
        "SELECT e.season, e.episode, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season >= 1 AND e.episode >= 1 ORDER BY e.season, e.episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0usize;
    for (season, episode, path) in rows {
        let found = match tv_order_episode(episodes, Some(Path::new(&path)), (season, episode)) {
            Some(e) => group_episode(std::slice::from_ref(e), e.season, e.episode),
            None => {
                let (id, s, e) = episode_target(db, show_id, tmdb_id, season, episode).await?;
                tmdb.episode(id, s, e).await
            }
        };
        match found {
            TmdbFetch::Found(ep) => {
                store_reenriched_episode(db, show_id, season, episode, Some(&ep)).await?;
            }
            TmdbFetch::DefinitiveMiss => {
                store_reenriched_episode(db, show_id, season, episode, None).await?;
            }
            TmdbFetch::Transient => return Ok(None),
        }
        done += 1;
    }
    Ok(Some(done))
}

/// Re-fetch title and air date for every regular-season episode of a show
/// through `chain` (or the local numbering on `tmdb_id` without one),
/// overwriting what is stored: a found episode clears its negcache, a
/// definitive miss clears the stale title and stamps the negcache. `None`
/// when a transient failure stopped the pass (rows done so far keep their
/// new values; the caller stores no key, so the next pass redoes the show).
pub(super) async fn reenrich_show_episodes(
    db: &Db,
    tmdb: &TmdbClient,
    show_id: i64,
    tmdb_id: i64,
    chain: Option<&SplitChain>,
) -> Result<Option<usize>, AppError> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT season, episode FROM episodes \
         WHERE show_id = ? AND season >= 1 AND episode >= 1 ORDER BY season, episode",
    )
    .bind(show_id)
    .fetch_all(&db.pool)
    .await?;
    let mut done = 0usize;
    for (season, episode) in rows {
        let (id, s, e) = chain
            .and_then(|c| c.map(season, episode))
            .unwrap_or((tmdb_id, season, episode));
        match tmdb.episode(id, s, e).await {
            TmdbFetch::Found(ep) => {
                store_reenriched_episode(db, show_id, season, episode, Some(&ep)).await?;
            }
            TmdbFetch::DefinitiveMiss => {
                store_reenriched_episode(db, show_id, season, episode, None).await?;
            }
            TmdbFetch::Transient => return Ok(None),
        }
        done += 1;
    }
    Ok(Some(done))
}
