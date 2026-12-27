//! Stray episode homing, absolute and in-season numbering placement, and unnumbered slot repair.

use super::*;

/// What [`fold_stray_folder_episodes`] changed.
#[derive(Debug, Default)]
pub(super) struct StrayReport {
    pub(super) moved: usize,
    pub(super) repointed: usize,
    pub(super) attached: usize,
    /// S0E0 rows whose file now parses to a numbered slot, moved onto it.
    pub(super) reslotted: usize,
    /// `(show_id, season, episode)` rows left untitled, for re-fetching.
    pub(super) refetch: Vec<(i64, i64, i64)>,
}

/// Put episodes filed under the wrong matched show back with their folder's.
/// A matched row's **home** is the show folder most of its files are in. An
/// episode of row R whose file is in another row Q's home (Q the only row at
/// home there, on another series) is a stray: before the folder-aware match,
/// "Scrubs.2026.S01E01" files keyed to the "scrubs" row of the 2004 series
/// and took its S01E01-E09 slots by resolution, hiding the original files;
/// 42 "Dragon Ball" files sat in "Dragon Ball Z". A stray goes back to R's
/// own file for that slot when R's home has one no row holds (the displaced
/// original, so the row keeps its watch state), else moves to Q
/// ([`move_episode`]). Then every file no row holds, in some row's home,
/// takes that row's slot for its parsed season and episode if the slot is
/// empty (a second copy of a held slot stays unbound). Local only: no TMDB
/// requests; a folder with no single home row is left alone.
#[cfg(test)]
pub(super) async fn fold_stray_folder_episodes(db: &Db) -> Result<StrayReport, AppError> {
    fold_stray_folder_episodes_under(db, SecondReading::Off).await
}

/// [`fold_stray_folder_episodes`] under the scan's second reading, which
/// only [`reslot_unnumbered_episodes`] reads.
pub(super) async fn fold_stray_folder_episodes_under(
    db: &Db,
    mode: SecondReading,
) -> Result<StrayReport, AppError> {
    use crate::show_match::show_folder;
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(db, &mut report, mode).await?;
    let rows: Vec<(i64, i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.show_id, e.season, e.episode, e.file_id, m.path \
         FROM episodes e JOIN media_files m ON m.id = e.file_id \
         JOIN shows s ON s.id = e.show_id WHERE s.tmdb_id IS NOT NULL",
    )
    .fetch_all(&db.pool)
    .await?;
    let series: HashMap<i64, i64> =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, tmdb_id FROM shows WHERE tmdb_id IS NOT NULL")
            .fetch_all(&db.pool)
            .await?
            .into_iter()
            .collect();
    let mut per_show: HashMap<i64, BTreeMap<PathBuf, usize>> = HashMap::new();
    let folder_of: Vec<Option<PathBuf>> =
        rows.iter().map(|r| show_folder(Path::new(&r.5))).collect();
    for (row, folder) in rows.iter().zip(&folder_of) {
        if let Some(folder) = folder {
            *per_show
                .entry(row.1)
                .or_default()
                .entry(folder.clone())
                .or_default() += 1;
        }
    }
    // A row's home: its single most-used folder (a tie has none).
    let mut home: HashMap<i64, PathBuf> = HashMap::new();
    for (show, folders) in &per_show {
        let best = folders.values().copied().max().unwrap_or(0);
        let mut top = folders.iter().filter(|(_, n)| **n == best);
        if let (Some((folder, _)), None) = (top.next(), top.next()) {
            home.insert(*show, folder.clone());
        }
    }
    let mut homed: HashMap<PathBuf, Vec<i64>> = HashMap::new();
    for (show, folder) in &home {
        homed.entry(folder.clone()).or_default().push(*show);
    }
    let home_row = |folder: &Path| match homed.get(folder).map(Vec::as_slice) {
        Some([only]) => Some(*only),
        _ => None,
    };

    // Files no episode row holds, by (folder, season, episode); the
    // highest-resolution file of a slot first.
    let unbound: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, m.video_height FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
         ORDER BY m.video_height DESC, m.id",
    )
    .fetch_all(&db.pool)
    .await?;
    let slot_of = |path: &str| -> Option<(PathBuf, i64, i64)> {
        let path = Path::new(path);
        let folder = show_folder(path)?;
        let name = path.file_name()?.to_str()?;
        // Only a number the name itself carries homes a file: the path
        // parser's second reading is the scan's own to apply ([`filed_reading`]).
        match filename::classify_without_fallback(filename::RootKind::Shows, path, name) {
            // Episode 0 is the parser's "no number found" ("s02e03.mkv"), not a slot.
            ParsedName::Episode {
                season, episode, ..
            } if episode > 0 => Some((folder, season, episode)),
            _ => None,
        }
    };
    let mut free: Vec<(i64, (PathBuf, i64, i64))> = unbound
        .iter()
        .filter(|(_, path, _)| {
            homed.contains_key(
                show_folder(Path::new(path))
                    .as_deref()
                    .unwrap_or(Path::new("")),
            )
        })
        .filter_map(|(id, path, _)| Some((*id, slot_of(path)?)))
        .collect();

    for (row, folder) in rows.iter().zip(&folder_of) {
        let &(ep_id, show, season, episode, file_id, _) = row;
        let (Some(folder), Some(own)) = (folder, home.get(&show)) else {
            continue;
        };
        if folder == own {
            continue;
        }
        let Some(target) = home_row(folder) else {
            continue;
        };
        if target == show || series.get(&target) == series.get(&show) {
            continue;
        }
        let original = free
            .iter()
            .position(|(_, slot)| slot.0 == *own && slot.1 == season && slot.2 == episode);
        if let Some(i) = original {
            let (original, _) = free.remove(i);
            sqlx::query("UPDATE episodes SET file_id = ? WHERE id = ?")
                .bind(original)
                .bind(ep_id)
                .execute(&db.pool)
                .await?;
            report.repointed += 1;
            let held: Option<i64> =
                sqlx::query_scalar("SELECT id FROM episodes WHERE file_id = ? LIMIT 1")
                    .bind(file_id)
                    .fetch_optional(&db.pool)
                    .await?;
            if held.is_none() {
                let path: String = sqlx::query_scalar("SELECT path FROM media_files WHERE id = ?")
                    .bind(file_id)
                    .fetch_one(&db.pool)
                    .await?;
                free.extend(slot_of(&path).map(|slot| (file_id, slot)));
            }
        } else {
            if let Some((s, e)) =
                move_episode(db, (ep_id, season, episode, file_id), target).await?
            {
                report.refetch.push((target, s, e));
            }
            report.moved += 1;
        }
    }

    for (file_id, (folder, season, episode)) in free {
        let Some(show) = home_row(&folder) else {
            continue;
        };
        let taken: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
        )
        .bind(show)
        .bind(season)
        .bind(episode)
        .fetch_optional(&db.pool)
        .await?;
        if taken.is_some() {
            continue;
        }
        upsert_episode(db, show, season, episode, file_id, None).await?;
        report.attached += 1;
        report.refetch.push((show, season, episode));
    }
    if report.moved + report.repointed + report.attached + report.reslotted > 0 {
        tracing::info!(
            target: "media_core::scanner",
            moved = report.moved,
            repointed = report.repointed,
            attached = report.attached,
            reslotted = report.reslotted,
            "episodes filed outside their show's folder went home"
        );
    }
    Ok(report)
}

/// Days before a file [`place_absolute_episodes`] could not place is
/// checked again (TMDB may add a season or an episode group meanwhile).
const ABSOLUTE_RECHECK_DAYS: i64 = 30;

/// Where series-wide number `number` falls in `order` (`(season, episode
/// count)` in season order): `(season, episode)`, or `None` past its end.
fn place_in_order(order: &[(i64, i64)], number: i64) -> Option<(i64, i64)> {
    let mut before = 0;
    for &(season, count) in order {
        if number <= before + count {
            return Some((season, number - before));
        }
        before += count;
    }
    None
}

/// Place every file named by a series-wide number ("One Piece - 517") that
/// the parser left unnumbered: no row holds it, or one holds it at episode
/// 0. Only a file in a "Season N" folder of a matched show's folder, with no
/// season marker in its name. The number is counted through each season
/// ordering TMDB has for the series ([`TmdbClient::season_orders`]) that
/// fits the show's numbered rows (no row's episode past its season's count:
/// TMDB's own One Piece seasons do not fit Sonarr's, its "TVDB Order" group
/// does). The file takes the slot only when every fitting ordering gives the
/// same one, in the file's own folder season, and no row has it; anything
/// else is left unplaced rather than guessed, and checked again after
/// [`ABSOLUTE_RECHECK_DAYS`]. A slot placed by TMDB's own seasons is
/// returned for its title; one placed by a group is not, as the episode
/// lookup goes by TMDB's own seasons.
///
/// A file no series-wide number places, in the same folders, is tried by
/// the numbers standing alone in its name ([`filename::bare_numbers`]),
/// each kept only within the folder season's episode count under every
/// fitting ordering (TMDB's own seasons when none fits). A name that parses
/// to a slot is not read this way. A lone `NEE` number whose first digit is the folder's
/// season names episode EE ("Season 1/family.ties.121": S01E21), unless a
/// file in that folder is named by a number that form cannot read
/// ("Dragonball.Z.-.038.-" beside "-.104.-": that release numbers the series
/// absolutely). Otherwise one to three numbers are each looked up on TMDB,
/// and the file takes the one whose episode title stands whole in its name
/// ("Season 1/A. 1 Anthony's Friend": S01E01 "Anthony's Friend"); none or
/// several such numbers leave it unplaced. Such a slot is the folder's own,
/// so it is re-fetched for its title as any row of the show is. Returns
/// files placed and slots to re-fetch.
pub(super) async fn place_absolute_episodes(
    db: &Db,
    tmdb: &TmdbClient,
) -> Result<(usize, Vec<(i64, i64, i64)>), AppError> {
    use crate::show_match::{season_dir_number, show_folder};
    let since = (Utc::now() - chrono::Duration::days(ABSOLUTE_RECHECK_DAYS)).to_rfc3339();
    let rows: Vec<(i64, String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, \
         (SELECT e.id FROM episodes e WHERE e.file_id = m.id ORDER BY e.id LIMIT 1), \
         (SELECT e.show_id FROM episodes e WHERE e.file_id = m.id ORDER BY e.id LIMIT 1) \
         FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id AND e.episode > 0) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM absolute_episode_checks c \
                         WHERE c.file_id = m.id AND c.checked_at > ?) \
         ORDER BY m.video_height DESC, m.id",
    )
    .bind(&since)
    .fetch_all(&db.pool)
    .await?;
    // Per show: its TMDB id, the orderings that fit its rows, and whether
    // TMDB's own seasons are one of them. `None`: nothing to place by.
    type Fit = Option<(i64, Vec<Vec<(i64, i64)>>, bool, Vec<(i64, i64)>)>;
    let mut fits: HashMap<i64, Fit> = HashMap::new();
    let mut absolute_folders: HashMap<String, bool> = HashMap::new();
    let mut placed = 0usize;
    let mut refetch = Vec::new();
    for (file_id, path, held, held_show) in rows {
        let file = Path::new(&path);
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let number = filename::absolute_number(name);
        // A name that parses to a slot (another file holds it) is not read
        // again by its other numbers.
        // (Without the path parser's second reading: a file it numbered has
        // its row already, and this pass reads the others as it always did.)
        let parsed = matches!(
            filename::classify_without_fallback(filename::RootKind::Shows, file, name),
            ParsedName::Episode { episode, .. } if episode > 0
        );
        let bare = if parsed {
            Vec::new()
        } else {
            filename::bare_numbers(name)
        };
        if number.is_none() && bare.is_empty() {
            continue;
        }
        let Some(season) = file
            .parent()
            .and_then(|d| d.file_name()?.to_str())
            .and_then(season_dir_number)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let show = match held_show {
            Some(show) => Some(show),
            None => match show_folder(file).as_deref().and_then(Path::to_str) {
                Some(folder) => {
                    let shows: Vec<i64> = sqlx::query_scalar(
                        "SELECT DISTINCT e.show_id FROM episodes e \
                         JOIN media_files m ON m.id = e.file_id \
                         JOIN shows s ON s.id = e.show_id \
                         WHERE s.tmdb_id IS NOT NULL AND m.path >= ? AND m.path < ? LIMIT 2",
                    )
                    .bind(format!("{folder}/"))
                    .bind(format!("{folder}0"))
                    .fetch_all(&db.pool)
                    .await?;
                    match shows.as_slice() {
                        [only] => Some(*only),
                        _ => None,
                    }
                }
                None => None,
            },
        };
        let Some(show) = show else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(vacant) = fits.entry(show) {
            let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
                .bind(show)
                .fetch_optional(&db.pool)
                .await?
                .flatten();
            let fit = match tmdb_id {
                None => None,
                Some(tmdb_id) => match tmdb.season_orders(tmdb_id).await {
                    TmdbFetch::Transient => continue,
                    TmdbFetch::DefinitiveMiss => None,
                    TmdbFetch::Found(orders) => {
                        let numbered: Vec<(i64, i64)> = sqlx::query_as(
                            "SELECT season, MAX(episode) FROM episodes \
                             WHERE show_id = ? AND season > 0 AND episode > 0 GROUP BY season",
                        )
                        .bind(show)
                        .fetch_all(&db.pool)
                        .await?;
                        let fits_rows = |order: &Vec<(i64, i64)>| {
                            numbered.iter().all(|(s, max)| {
                                order.iter().any(|(os, count)| os == s && count >= max)
                            })
                        };
                        // A placed row is re-fetched where a lookup finds it:
                        // TMDB's own seasons fit, or its TVDB order is chosen.
                        let own = orders.first().is_some_and(fits_rows)
                            || show_episode_group(db, show, tmdb_id).await?.is_some();
                        let own_order = orders.first().cloned().unwrap_or_default();
                        Some((
                            tmdb_id,
                            orders.into_iter().filter(fits_rows).collect(),
                            own,
                            own_order,
                        ))
                    }
                },
            };
            vacant.insert(fit);
        }
        let mut slot = None;
        let mut own = false;
        let mut rule = "absolute";
        if let Some(Some((tmdb_id, orders, own_fits, own_order))) = fits.get(&show) {
            let slots: Vec<Option<(i64, i64)>> = number
                .map(|n| orders.iter().map(|o| place_in_order(o, n)).collect())
                .unwrap_or_default();
            if let Some((Some(first), rest)) = slots.split_first()
                && rest.iter().all(|s| *s == Some(*first))
                && first.0 == season
            {
                slot = Some(*first);
                own = *own_fits;
            }
            // The folder season's episode count under every fitting order, or
            // under TMDB's own seasons when none fits the whole show (Family
            // Ties: later seasons run past TMDB's, season 1 does not).
            let count_in =
                |o: &Vec<(i64, i64)>| o.iter().find(|(s, _)| *s == season).map_or(0, |(_, c)| *c);
            let count = if orders.is_empty() {
                count_in(own_order)
            } else {
                orders.iter().map(count_in).min().unwrap_or(0)
            };
            let in_season: Vec<i64> = bare
                .iter()
                .copied()
                .filter(|n| (1..=count).contains(n))
                .collect();
            if slot.is_none()
                && let Some(episode) =
                    filename::season_digits_episode(&bare, season).filter(|e| *e <= count)
            {
                let folder = file.parent().and_then(Path::to_str).unwrap_or_default();
                let absolute = match absolute_folders.get(folder) {
                    Some(absolute) => *absolute,
                    None => {
                        let absolute = folder_numbers_absolutely(db, folder, season).await?;
                        absolute_folders.insert(folder.to_string(), absolute);
                        absolute
                    }
                };
                if !absolute {
                    slot = Some((season, episode));
                    own = true;
                    rule = "season digits";
                }
            } else if slot.is_none() && (1..=3).contains(&in_season.len()) {
                match titled_number(db, tmdb, (show, *tmdb_id, season), &in_season, name).await? {
                    TmdbFetch::Transient => continue,
                    TmdbFetch::DefinitiveMiss => {}
                    TmdbFetch::Found(episode) => {
                        slot = Some((season, episode));
                        own = true;
                        rule = "titled number";
                    }
                }
            }
        }
        let free = match slot {
            Some((s, e)) => sqlx::query_scalar::<_, i64>(
                "SELECT id FROM episodes WHERE show_id = ? AND season = ? AND episode = ?",
            )
            .bind(show)
            .bind(s)
            .bind(e)
            .fetch_optional(&db.pool)
            .await?
            .is_none(),
            None => false,
        };
        let Some((s, e)) = slot.filter(|_| free) else {
            sqlx::query(
                "INSERT INTO absolute_episode_checks (file_id, checked_at) VALUES (?, ?) \
                 ON CONFLICT(file_id) DO UPDATE SET checked_at = excluded.checked_at",
            )
            .bind(file_id)
            .bind(now_rfc3339())
            .execute(&db.pool)
            .await?;
            continue;
        };
        let moved = match held {
            Some(ep_id) => move_episode(db, (ep_id, s, e, file_id), show).await?,
            None => {
                upsert_episode(db, show, s, e, file_id, None).await?;
                Some((s, e))
            }
        };
        if own && let Some((s, e)) = moved {
            refetch.push((show, s, e));
        }
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            rule,
            season = s,
            episode = e,
            path = %path,
            "unnumbered file placed in its season"
        );
        placed += 1;
    }
    Ok((placed, refetch))
}

/// An episode row of one season with its file: id, show, episode, title,
/// file path and video height.
type SlotRow = (i64, i64, i64, Option<String>, String, Option<i64>);

/// Hand a held slot to the unbound file its title names, when the file
/// holding it is named for another episode. The Wiggles (live 2026-11-29):
/// Amazon's season 2 runs one episode behind TVDB's and TMDB's from episode
/// 4, so "S02E04.Your.Body" held S02E04 "Dressing Up" while the file named
/// "WIGGLES TV - S2 - 04 - DRESSING UP" stayed an unbound second copy. Only
/// a file no row holds, in a "Season N" folder of one show's rows, is
/// considered. Its slot is the one its name parses to in that season, or,
/// for a name that parses to none ("C. 3 Murray's Shirt"), a number standing
/// alone in it. The file takes the slot only when the slot's title (not a
/// placeholder) stands whole in its name and not in the holder's, the
/// holder's name carries the whole title of another episode of that season,
/// the file is at least the holder's resolution ([`upsert_episode`] would
/// not undo it), and exactly one slot qualifies. The row keeps its id and
/// watch state; the holder becomes the unbound copy. Local only. Returns
/// rows re-pointed.
pub(super) async fn repoint_mistitled_slots(db: &Db) -> Result<usize, AppError> {
    use crate::show_match::season_dir_number;
    use crate::tmdb_split::normalized_name;
    let unbound: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT m.id, m.path, m.video_height FROM media_files m \
         WHERE NOT EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = m.id) \
         AND NOT EXISTS (SELECT 1 FROM movies v WHERE v.file_id = m.id) ORDER BY m.id",
    )
    .fetch_all(&db.pool)
    .await?;
    let words = |name: &str| format!(" {} ", normalized_name(name));
    let has = |words: &str, title: &str| words.contains(&format!(" {title} "));
    let mut repointed = 0usize;
    for (file_id, path, height) in unbound {
        let file = Path::new(&path);
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(folder) = file.parent().and_then(Path::to_str) else {
            continue;
        };
        let Some(season) = file
            .parent()
            .and_then(|d| d.file_name()?.to_str())
            .and_then(season_dir_number)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let candidates =
            match filename::classify_without_fallback(filename::RootKind::Shows, file, name) {
                ParsedName::Episode {
                    season: s, episode, ..
                } if episode > 0 => {
                    if s != season {
                        continue;
                    }
                    vec![episode]
                }
                _ => filename::bare_numbers(name),
            };
        if candidates.is_empty() {
            continue;
        }
        // The season's rows of the one show filed from this folder.
        let rows: Vec<SlotRow> = sqlx::query_as(
            "SELECT e.id, e.show_id, e.episode, e.title, m.path, m.video_height \
             FROM episodes e JOIN media_files m ON m.id = e.file_id \
             WHERE e.season = ? AND e.show_id IN (SELECT DISTINCT e2.show_id FROM episodes e2 \
             JOIN media_files m2 ON m2.id = e2.file_id WHERE m2.path >= ? AND m2.path < ?)",
        )
        .bind(season)
        .bind(format!("{folder}/"))
        .bind(format!("{folder}0"))
        .fetch_all(&db.pool)
        .await?;
        if rows.iter().map(|r| r.1).collect::<HashSet<_>>().len() != 1 {
            continue;
        }
        let titles: Vec<(i64, String)> = rows
            .iter()
            .filter_map(|r| Some((r.2, normalized_name(r.3.as_deref()?))))
            .filter(|(e, t)| !t.is_empty() && *t != format!("episode {e}"))
            .collect();
        let own = words(name);
        let picks: Vec<_> = rows
            .iter()
            .filter(|r| candidates.contains(&r.2))
            .filter(|r| {
                let Some((_, title)) = titles.iter().find(|(e, _)| *e == r.2) else {
                    return false;
                };
                let held = words(
                    Path::new(&r.4)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default(),
                );
                has(&own, title)
                    && !has(&held, title)
                    && titles
                        .iter()
                        .any(|(e, other)| *e != r.2 && has(&held, other))
                    && height.unwrap_or(0) >= r.5.unwrap_or(0)
            })
            .collect();
        let [(ep_id, show, episode, _, held_path, _)] = picks.as_slice() else {
            continue;
        };
        sqlx::query("UPDATE episodes SET file_id = ? WHERE id = ?")
            .bind(file_id)
            .bind(ep_id)
            .execute(&db.pool)
            .await?;
        tracing::info!(
            target: "media_core::scanner",
            show_id = show,
            season,
            episode,
            path = %path,
            was = %held_path,
            "held slot handed to the file its title names"
        );
        repointed += 1;
    }
    Ok(repointed)
}

/// Whether a file in `folder` (a "Season N" folder) is named by a
/// series-wide number the `NEE` form cannot read in `season`
/// ([`filename::season_digits_episode`]): "Dragonball.Z.-.038.-" in "Season
/// 1" says that release numbers the series absolutely, so its "104" is
/// episode 104, not S01E04.
async fn folder_numbers_absolutely(db: &Db, folder: &str, season: i64) -> Result<bool, AppError> {
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM media_files WHERE path >= ? AND path < ?")
            .bind(format!("{folder}/"))
            .bind(format!("{folder}0"))
            .fetch_all(&db.pool)
            .await?;
    Ok(paths
        .iter()
        .filter_map(|p| Path::new(p).file_name()?.to_str())
        .filter_map(filename::absolute_number)
        .any(|n| filename::season_digits_episode(&[n], season).is_none()))
}

/// The one of `numbers` whose TMDB episode title (episode n of the folder
/// season, through [`lookup_episode`]) stands whole in the file's `name`
/// ("A. 1 Anthony's Friend": 1, S01E01 "Anthony's Friend"). A missing or
/// placeholder ("Episode 3") title matches nothing. `DefinitiveMiss` when
/// none or several match; `Transient` when a lookup failed, so the file is
/// tried again next scan.
async fn titled_number(
    db: &Db,
    tmdb: &TmdbClient,
    (show, tmdb_id, season): (i64, i64, i64),
    numbers: &[i64],
    name: &str,
) -> Result<TmdbFetch<i64>, AppError> {
    use crate::tmdb_split::normalized_name;
    let words = format!(" {} ", normalized_name(name));
    let mut matched = Vec::new();
    for &n in numbers {
        let title = match lookup_episode(db, tmdb, (show, tmdb_id), season, n, None).await? {
            TmdbFetch::Found(episode) => episode.title,
            TmdbFetch::DefinitiveMiss => None,
            TmdbFetch::Transient => return Ok(TmdbFetch::Transient),
        };
        let Some(title) = title.map(|t| normalized_name(&t)) else {
            continue;
        };
        if !title.is_empty()
            && title != format!("episode {n}")
            && words.contains(&format!(" {title} "))
        {
            matched.push(n);
        }
    }
    Ok(match matched.as_slice() {
        [only] => TmdbFetch::Found(*only),
        _ => TmdbFetch::DefinitiveMiss,
    })
}

/// Re-number every episode row the parser filed wrong before. A name it
/// could not number ("S01E02 - Title.mkv", "Show.E02", "Show - 05") was
/// filed at season 0, episode 0, so one file per show took that slot and the
/// rest of the folder stayed unbound; a resolution read as a marker filed
/// "Dora.13.Surprise.TVRip.640x480" at S40E480. Such a row moves to the slot
/// its file parses to now, on the same show, keeping its watch state
/// ([`move_episode`]); when another row already has the slot (the backfill
/// bound the file there, or a second copy holds it) the two fold the same
/// way. Local only.
///
/// Under [`SecondReading::On`] the slot may be the path parser's
/// ([`filed_reading`]), so a row the scan filed at S0E0 before the second
/// reading applied moves too. A dry run lists such a file from the scan
/// loop, not here.
pub(super) async fn reslot_unnumbered_episodes(
    db: &Db,
    report: &mut StrayReport,
    mode: SecondReading,
) -> Result<(), AppError> {
    let mode = match mode {
        SecondReading::On => SecondReading::On,
        SecondReading::Off | SecondReading::DryRun => SecondReading::Off,
    };
    let rows: Vec<(i64, i64, i64, i64, i64, String)> = sqlx::query_as(
        "SELECT e.id, e.show_id, e.season, e.episode, e.file_id, m.path FROM episodes e \
         JOIN media_files m ON m.id = e.file_id \
         WHERE (e.season = 0 AND e.episode = 0) OR m.path GLOB '*[0-9][0-9][0-9]x[0-9][0-9][0-9]*'",
    )
    .fetch_all(&db.pool)
    .await?;
    for (ep_id, show, was_season, was_episode, file_id, path) in rows {
        let path = Path::new(&path);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let unnumbered = (was_season, was_episode) == (0, 0);
        if !unnumbered && !filename::has_resolution_token(name) {
            continue;
        }
        let parsed = match filed_reading(db, mode, filename::RootKind::Shows, path, name).await? {
            ParsedName::Episode {
                season, episode, ..
            } if (season, episode) != (was_season, was_episode)
                && (unnumbered || (season, episode) == (0, 0)) =>
            {
                Some((season, episode))
            }
            _ => None,
        };
        let slot = match parsed {
            Some(slot) => Some(slot),
            None if unnumbered => year_folder_slot(db, show, path, name).await?,
            None => None,
        };
        let Some((season, episode)) = slot else {
            continue;
        };
        if let Some(slot) = move_episode(db, (ep_id, season, episode, file_id), show).await? {
            report.refetch.push((show, slot.0, slot.1));
        }
        report.reslotted += 1;
    }
    Ok(())
}

/// The slot of a file named by a year season ("Season 2006/MythBusters -
/// S2006E25 - Firearms Folklore", [`filename::year_season_marker`]): that
/// episode, in the one season every numbered row of `show` in the same
/// "Season <year>" folder has (2006's other files are S04Exx, so S04E25).
/// None when the folder is not that year's, or its rows disagree or are
/// absent: a year with no sibling to say its season is not guessed.
async fn year_folder_slot(
    db: &Db,
    show: i64,
    path: &Path,
    name: &str,
) -> Result<Option<(i64, i64)>, AppError> {
    let Some((year, episode)) = filename::year_season_marker(name) else {
        return Ok(None);
    };
    let Some(dir) = path.parent() else {
        return Ok(None);
    };
    let folder_year = dir
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::show_match::season_dir_number);
    let Some(dir) = dir.to_str().filter(|_| folder_year == Some(year)) else {
        return Ok(None);
    };
    let seasons: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT e.season FROM episodes e JOIN media_files m ON m.id = e.file_id \
         WHERE e.show_id = ? AND e.season > 0 AND e.episode > 0 \
         AND m.path >= ? AND m.path < ? LIMIT 2",
    )
    .bind(show)
    .bind(format!("{dir}/"))
    .bind(format!("{dir}0"))
    .fetch_all(&db.pool)
    .await?;
    Ok(match seasons.as_slice() {
        [only] => Some((*only, episode)),
        _ => None,
    })
}

/// Fetch title and air date for untitled `(show_id, season, episode)` rows;
/// stops at the first transient failure (the scan's backfill retries).
pub(super) async fn refetch_episodes(
    db: &Db,
    tmdb: &TmdbClient,
    rows: &[(i64, i64, i64)],
) -> Result<usize, AppError> {
    let mut done = 0usize;
    for &(show, season, episode) in rows {
        let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
            .bind(show)
            .fetch_optional(&db.pool)
            .await?
            .flatten();
        let Some(tmdb_id) = tmdb_id else {
            continue;
        };
        match lookup_episode(db, tmdb, (show, tmdb_id), season, episode, None).await? {
            TmdbFetch::Found(ep) => upsert_episode_metadata(db, show, season, episode, &ep).await?,
            TmdbFetch::DefinitiveMiss => {
                record_episode_lookup_failure(db, show, season, episode).await?;
            }
            TmdbFetch::Transient => break,
        }
        done += 1;
    }
    Ok(done)
}
