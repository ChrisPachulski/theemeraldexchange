//! The route tables of the internal services (media-core, the transcoder,
//! iptv): every route each one serves, as data.
//!
//! Each service builds its axum router by walking its table and mapping the
//! route id to a handler in an exhaustive `match`; the gateway states a
//! policy for each id in another exhaustive `match` and forwards only what
//! matches a table entry. So a route cannot be served without an id here, and
//! an id cannot exist without both a handler and a gateway policy: a missing
//! one is a compile error in that crate.
//!
//! Paths are whole (never nested) and use axum's syntax: `{name}` captures
//! exactly one segment; there are no wildcards. A `GET` entry also answers
//! `HEAD`, as axum's `get` does.

/// The methods the services route on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    /// True when a request with HTTP method `name` is served by a route
    /// registered for `self` (`HEAD` rides on `GET`).
    pub fn serves(self, name: &str) -> bool {
        name == self.as_str() || (self == Method::Get && name == "HEAD")
    }
}

/// One served route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route<Id: 'static> {
    pub id: Id,
    pub method: Method,
    pub path: &'static str,
}

/// One segment of a route path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    Static(&'static str),
    Param(&'static str),
}

/// The segments of a table path (`/a/{b}` is `[Static("a"), Param("b")]`).
pub fn segments(path: &'static str) -> impl Iterator<Item = Segment> {
    path.split('/').skip(1).map(
        |s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(name) => Segment::Param(name),
            None => Segment::Static(s),
        },
    )
}

/// The table path that `request` (already split into decoded segments)
/// selects among `paths`, and its captures by name; None when nothing
/// matches. The choice is the one axum's matcher makes: at the first segment
/// where two candidates differ, a literal beats a capture.
pub fn match_path(
    paths: impl IntoIterator<Item = &'static str>,
    request: &[String],
) -> Option<(&'static str, Vec<(&'static str, &str)>)> {
    let mut best: Option<(&'static str, Vec<bool>)> = None;
    for path in paths {
        let mut literal = Vec::with_capacity(request.len());
        let mut pattern = segments(path);
        let fits = request.iter().all(|have| match pattern.next() {
            Some(Segment::Static(s)) => {
                literal.push(true);
                s == have
            }
            Some(Segment::Param(_)) => {
                literal.push(false);
                !have.is_empty()
            }
            None => false,
        }) && pattern.next().is_none();
        if fits && best.as_ref().is_none_or(|(_, b)| literal > *b) {
            best = Some((path, literal));
        }
    }
    let (path, _) = best?;
    let captures = segments(path)
        .zip(request)
        .filter_map(|(seg, have)| match seg {
            Segment::Param(name) => Some((name, have.as_str())),
            Segment::Static(_) => None,
        })
        .collect();
    Some((path, captures))
}

macro_rules! route_table {
    (
        $(#[$meta:meta])*
        $name:ident, $table:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $method:ident $path:literal, )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name {
            $( $(#[$vmeta])* $variant, )*
        }

        /// Every route of the service, in declaration order.
        pub const $table: &[Route<$name>] = &[
            $( Route { id: $name::$variant, method: Method::$method, path: $path }, )*
        ];

        impl $name {
            /// This id's table entry.
            pub const fn route(self) -> &'static Route<$name> {
                &$table[self as usize]
            }
        }
    };
}

route_table! {
    /// media-core (`crates/media-core/src/routes/`).
    MediaRoute, MEDIA_ROUTES {
        Health = Get "/health",
        Version = Get "/version",
        ListMovies = Get "/api/media/movies",
        GetMovie = Get "/api/media/movies/{id}",
        ListShows = Get "/api/media/shows",
        GetShow = Get "/api/media/shows/{id}",
        ListShowEpisodes = Get "/api/media/shows/{id}/episodes",
        ListEpisodes = Get "/api/media/episodes",
        GetEpisode = Get "/api/media/episodes/{id}",
        ListArtists = Get "/api/media/music/artists",
        ListAlbums = Get "/api/media/music/albums",
        ListTracks = Get "/api/media/music/tracks",
        PlayGrant = Post "/api/media/play/{kind}/{id}/grant",
        GetWatch = Get "/api/media/watch",
        PostWatch = Post "/api/media/watch",
        DeleteWatch = Delete "/api/media/watch",
        NextUp = Get "/api/media/watch/next-up",
        WatchBulk = Post "/api/media/watch/bulk",
        DeleteWatchOne = Delete "/api/media/watch/{kind}/{id}",
        ListPlaylists = Get "/api/media/playlists",
        CreatePlaylist = Post "/api/media/playlists",
        GetPlaylist = Get "/api/media/playlists/{id}",
        RenamePlaylist = Put "/api/media/playlists/{id}",
        DeletePlaylist = Delete "/api/media/playlists/{id}",
        AddPlaylistItem = Post "/api/media/playlists/{id}/items",
        ReorderPlaylist = Put "/api/media/playlists/{id}/items",
        DeletePlaylistItem = Delete "/api/media/playlists/{id}/items",
        ListCollections = Get "/api/media/collections",
        CreateCollection = Post "/api/media/collections",
        GetCollection = Get "/api/media/collections/{id}",
        RenameCollection = Put "/api/media/collections/{id}",
        DeleteCollection = Delete "/api/media/collections/{id}",
        AddCollectionItem = Post "/api/media/collections/{id}/items",
        DeleteCollectionItem = Delete "/api/media/collections/{id}/items",
        ListPhotos = Get "/api/media/photos",
        PhotoFile = Get "/api/media/photos/{id}/file",
        GetImage = Get "/api/media/images/{kind}/{id}",
        ShowTheme = Get "/api/media/theme/show/{id}",
        ListAudiobooks = Get "/api/media/audiobooks",
        GetAudiobook = Get "/api/media/audiobooks/{id}",
        YoutubeChannels = Get "/api/media/youtube/channels",
        YoutubeChannelArt = Get "/api/media/youtube/channel-art",
        YoutubeVideos = Get "/api/media/youtube/videos",
        YoutubeThumb = Get "/api/media/youtube/videos/{id}/thumb",
        ListPodcasts = Get "/api/media/podcasts",
        AddPodcast = Post "/api/media/podcasts",
        DeletePodcast = Delete "/api/media/podcasts/{id}",
        RefreshPodcast = Post "/api/media/podcasts/{id}/refresh",
        ListPodcastEpisodes = Get "/api/media/podcasts/{id}/episodes",
        SubtitleJobStatus = Get "/api/media/subtitles/status",
        SubtitleCoverage = Get "/api/media/subtitles/coverage",
        GetSubtitleSchedule = Get "/api/media/subtitles/schedule",
        PutSubtitleSchedule = Put "/api/media/subtitles/schedule",
        ListSubtitles = Get "/api/media/subtitles/{kind}/{id}",
        SubtitleFile = Get "/api/media/subtitles/{kind}/{id}/file",
        DownloadSubtitle = Post "/api/media/subtitles/{kind}/{id}/download",
        TranscribeSubtitle = Post "/api/media/subtitles/{kind}/{id}/transcribe",
        PreparePictureSubtitles = Post "/api/media/subtitles/{kind}/{id}/prepare-picture",
        GetMarkers = Get "/api/media/markers",
        PutMarker = Put "/api/media/markers",
        DeleteMarker = Delete "/api/media/markers",
        MarkerCoverage = Get "/api/media/markers/coverage",
        GetContentMarks = Get "/api/media/content-marks/{kind}/{id}",
        PutContentMarks = Put "/api/media/content-marks",
        PostManualMark = Post "/api/media/content-marks/manual",
        ListReviewFilms = Get "/api/media/content-marks/review",
        GetTitleReview = Get "/api/media/content-marks/review/{kind}/{id}",
        PutContentMark = Put "/api/media/content-marks/{id}",
        PostReviewed = Post "/api/media/content-marks/reviewed",
        DeleteContentMark = Delete "/api/media/content-marks/{id}",
        ListContentReports = Get "/api/media/content-reports",
        PostContentReport = Post "/api/media/content-reports",
        GetChapters = Get "/api/media/chapters/{kind}/{id}",
        MomentsStatus = Get "/api/media/moments",
        SearchMoments = Post "/api/media/moments/search",
        ImportBackup = Post "/api/media/import/backup",
        ImportWatch = Post "/api/media/import/watch",
        TriggerScan = Post "/api/media/scan",
        ScanStatus = Get "/api/media/scan/status",
        RefreshTitle = Post "/api/media/refresh/{kind}/{id}",
        MatchCandidates = Get "/api/media/match/{kind}/{id}/candidates",
        FixMatch = Post "/api/media/match/{kind}/{id}",
        ListDuplicates = Get "/api/media/duplicates",
        ListLanguageChecks = Get "/api/media/language-checks",
        ListSecondReading = Get "/api/media/second-reading",
        StreamFile = Get "/api/media/stream/{kind}/{id}",
        StreamSubtitles = Get "/api/media/stream/{kind}/{id}/subtitles",
        StreamSubtitleTrack = Get "/api/media/stream/{kind}/{id}/subs/{file}",
        ListRoomSessions = Get "/api/media/room/sessions",
        CreateRoomSession = Post "/api/media/room/sessions",
        DeleteRoomSession = Delete "/api/media/room/sessions/{id}",
        RoomSignal = Get "/api/media/room/sessions/{id}/signal.m4a",
        AddRoomCapture = Post "/api/media/room/sessions/{id}/captures",
        SolveRoomSession = Post "/api/media/room/sessions/{id}/solve",
        ListRoomProfiles = Get "/api/media/room/profiles",
        DeleteRoomProfile = Delete "/api/media/room/profiles/{id}",
    }
}

route_table! {
    /// The transcoder (`crates/transcoder/src/routes.rs`).
    TranscodeRoute, TRANSCODE_ROUTES {
        Health = Get "/health",
        Version = Get "/version",
        Grant = Post "/api/transcode/grant",
        Warm = Post "/api/transcode/warm",
        LangId = Post "/api/transcode/langid",
        Subtext = Post "/api/transcode/subtext",
        SubtitlesPrepare = Post "/api/transcode/subtitles/prepare",
        SubtitlesTracks = Post "/api/transcode/subtitles/tracks",
        SubtitlesTrack = Post "/api/transcode/subtitles/track",
        SessionManifest = Get "/api/transcode/session/{id}/index.m3u8",
        SessionSubtitles = Get "/api/transcode/session/{id}/subtitles",
        SessionSubtitleTrack = Get "/api/transcode/session/{id}/subs/{file}",
        SessionSegment = Get "/api/transcode/session/{id}/{segment}",
        SessionHeartbeat = Post "/api/transcode/session/{id}/heartbeat",
        SessionSeek = Post "/api/transcode/session/{id}/seek",
        SessionStop = Post "/api/transcode/session/{id}/stop",
        ListSessions = Get "/api/transcode/sessions",
    }
}

route_table! {
    /// The iptv service (`crates/iptv/src/{api,streams,dvr}.rs`, `dvr/rules.rs`, `tuner/api.rs`). The `Dvr*`
    /// routes are served only with DVR enabled.
    IptvRoute, IPTV_ROUTES {
        Healthz = Get "/healthz",
        Categories = Get "/api/iptv/categories",
        ListLive = Get "/api/iptv/live",
        ListVod = Get "/api/iptv/vod",
        VodDetail = Get "/api/iptv/vod/{id}",
        ListSeries = Get "/api/iptv/series",
        SeriesDetail = Get "/api/iptv/series/{id}",
        EpgNow = Get "/api/iptv/epg/now",
        EpgChannel = Get "/api/iptv/epg/channel/{id}",
        EpgGrid = Get "/api/iptv/epg/grid",
        EpgSearch = Get "/api/iptv/epg/search",
        Favorites = Get "/api/iptv/favorites",
        AddFavorite = Post "/api/iptv/favorites",
        RemoveFavorite = Delete "/api/iptv/favorites/{kind}/{item_id}",
        History = Get "/api/iptv/history",
        PutHistory = Post "/api/iptv/history",
        MintPlaylistToken = Post "/api/iptv/playlist/token",
        ListPlaylistTokens = Get "/api/iptv/playlist/tokens",
        RevokePlaylistToken = Delete "/api/iptv/playlist/tokens/{jti}",
        PlaylistM3u = Get "/api/iptv/playlist.m3u",
        InternalRevokeTokens = Post "/internal/members/{sub}/revoke-playlist-tokens",
        InternalEraseMember = Delete "/internal/members/{sub}",
        InternalAvailability = Post "/internal/availability",
        InternalActivity = Get "/internal/activity",
        ListSessions = Get "/api/iptv/sessions",
        ReleaseSession = Delete "/api/iptv/sessions/{id}",
        LiveGrant = Post "/api/iptv/stream/live/{id}/grant",
        CatchupGrant = Post "/api/iptv/stream/catchup/{id}/grant",
        VodGrant = Post "/api/iptv/stream/vod/{id}/grant",
        SeriesGrant = Post "/api/iptv/stream/series/{id}/grant",
        LiveTs = Get "/api/iptv/stream/live/{file}",
        RemuxManifest = Get "/api/iptv/stream/live/{id}/remux/index.m3u8",
        RemuxSeg = Get "/api/iptv/stream/live/{id}/remux/seg",
        CatchupTs = Get "/api/iptv/stream/catchup/{id}/{start}/{file}",
        VodBytes = Get "/api/iptv/stream/vod/{id}/{ext}",
        SeriesBytes = Get "/api/iptv/stream/series/{id}/{ext}",
        Segment = Get "/api/iptv/stream/segment",
        ListTuners = Get "/api/iptv/tuners",
        AddTuner = Post "/api/iptv/tuners",
        DiscoverTuners = Post "/api/iptv/tuners/discover",
        TunerScanStatus = Get "/api/iptv/tuners/{device}/scan",
        TunerScan = Post "/api/iptv/tuners/{device}/scan",
        TunerLineup = Get "/api/iptv/tuners/{device}/lineup",
        RefreshTunerLineup = Post "/api/iptv/tuners/{device}/lineup",
        SetTunerChannel = Put "/api/iptv/tuners/{device}/channels/{stream_id}",
        RemoveTuner = Delete "/api/iptv/tuners/{device}",
        DvrList = Get "/api/dvr/recordings",
        DvrSchedule = Post "/api/dvr/recordings",
        DvrGet = Get "/api/dvr/recordings/{id}",
        DvrEdit = Patch "/api/dvr/recordings/{id}",
        DvrDelete = Delete "/api/dvr/recordings/{id}",
        DvrGrant = Post "/api/dvr/recordings/{id}/grant",
        DvrPlay = Get "/api/dvr/recordings/{id}/play",
        DvrWatch = Get "/api/dvr/recordings/{id}/hls/{file}",
        DvrConflicts = Get "/api/dvr/conflicts",
        DvrRules = Get "/api/dvr/rules",
        DvrCreateRule = Post "/api/dvr/rules",
        DvrPreviewRule = Post "/api/dvr/rules/preview",
        DvrRuleFromProgramme = Post "/api/dvr/rules/from-programme",
        DvrRule = Get "/api/dvr/rules/{id}",
        DvrEditRule = Patch "/api/dvr/rules/{id}",
        DvrDeleteRule = Delete "/api/dvr/rules/{id}",
        DvrRuleUpcoming = Get "/api/dvr/rules/{id}/upcoming",
        DvrMarkers = Get "/api/dvr/recordings/{id}/markers",
        DvrPutMarker = Put "/api/dvr/recordings/{id}/markers",
        DvrDeleteMarker = Delete "/api/dvr/recordings/{id}/markers/{marker_id}",
    }
}

impl IptvRoute {
    /// Served only when the iptv service runs with DVR enabled.
    pub const fn is_dvr(self) -> bool {
        matches!(
            self,
            IptvRoute::DvrList
                | IptvRoute::DvrSchedule
                | IptvRoute::DvrGet
                | IptvRoute::DvrDelete
                | IptvRoute::DvrGrant
                | IptvRoute::DvrPlay
                | IptvRoute::DvrWatch
                | IptvRoute::DvrEdit
                | IptvRoute::DvrConflicts
                | IptvRoute::DvrRules
                | IptvRoute::DvrCreateRule
                | IptvRoute::DvrPreviewRule
                | IptvRoute::DvrRuleFromProgramme
                | IptvRoute::DvrRule
                | IptvRoute::DvrEditRule
                | IptvRoute::DvrDeleteRule
                | IptvRoute::DvrRuleUpcoming
                | IptvRoute::DvrMarkers
                | IptvRoute::DvrPutMarker
                | IptvRoute::DvrDeleteMarker
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn check<Id: Copy + std::fmt::Debug + PartialEq>(
        table: &'static [Route<Id>],
        of: fn(Id) -> &'static Route<Id>,
    ) {
        let mut seen = HashSet::new();
        for (i, r) in table.iter().enumerate() {
            assert_eq!(of(r.id).id, r.id, "row {i} is its id's entry");
            assert!(
                seen.insert((r.method, r.path)),
                "{:?} is listed twice",
                r.id
            );
            assert!(r.path.starts_with('/') && !r.path.ends_with('/'));
            for seg in segments(r.path) {
                let text = match seg {
                    Segment::Static(s) | Segment::Param(s) => s,
                };
                assert!(
                    !text.is_empty()
                        && text
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
                    "{}: a segment is a plain name or a whole-segment capture",
                    r.path
                );
            }
        }
    }

    #[test]
    fn tables_are_well_formed() {
        check(MEDIA_ROUTES, MediaRoute::route);
        check(TRANSCODE_ROUTES, TranscodeRoute::route);
        check(IPTV_ROUTES, IptvRoute::route);
    }

    fn pick(paths: &[&'static str], request: &str) -> Option<&'static str> {
        let request: Vec<String> = request.split('/').skip(1).map(String::from).collect();
        match_path(paths.iter().copied(), &request).map(|(p, _)| p)
    }

    #[test]
    fn a_literal_beats_a_capture_at_the_first_difference() {
        let paths = [
            "/s/{id}/index.m3u8",
            "/s/{id}/{segment}",
            "/live/{file}",
            "/live/{id}/grant",
            "/sub/status",
            "/sub/{kind}/{id}",
        ];
        assert_eq!(pick(&paths, "/s/a/index.m3u8"), Some("/s/{id}/index.m3u8"));
        assert_eq!(pick(&paths, "/s/a/seg.ts"), Some("/s/{id}/{segment}"));
        assert_eq!(pick(&paths, "/live/1.ts"), Some("/live/{file}"));
        assert_eq!(pick(&paths, "/live/1/grant"), Some("/live/{id}/grant"));
        assert_eq!(pick(&paths, "/sub/status"), Some("/sub/status"));
        assert_eq!(pick(&paths, "/sub/status/7"), Some("/sub/{kind}/{id}"));
        assert_eq!(pick(&paths, "/sub"), None);
        assert_eq!(pick(&paths, "/s/a"), None);
        assert_eq!(pick(&paths, "/s//seg.ts"), None, "a capture is never empty");
        assert_eq!(pick(&paths, "/s/a/seg.ts/x"), None);
    }

    /// Every table path instantiated with every literal of its service (and
    /// two plain values) in each capture: the path picked here is the one
    /// matchit, axum's matcher, picks.
    fn agrees_with_matchit<Id: Copy>(table: &'static [Route<Id>]) {
        let mut paths: Vec<&'static str> = table.iter().map(|r| r.path).collect();
        paths.sort_unstable();
        paths.dedup();
        let mut router = matchit::Router::new();
        for p in &paths {
            router.insert(*p, *p).unwrap();
        }
        let mut pool: Vec<&'static str> = vec!["x", "7"];
        for p in &paths {
            for seg in segments(p) {
                if let Segment::Static(s) = seg {
                    pool.push(s);
                }
            }
        }
        pool.sort_unstable();
        pool.dedup();
        let mut requests: Vec<String> = vec![];
        for p in &paths {
            let mut partial = vec![String::new()];
            for seg in segments(p) {
                let choices: &[&str] = match &seg {
                    Segment::Static(s) => std::slice::from_ref(s),
                    Segment::Param(_) => &pool,
                };
                partial = partial
                    .iter()
                    .flat_map(|head| choices.iter().map(move |c| format!("{head}/{c}")))
                    .collect();
            }
            // One segment short and one long, too.
            requests.push(format!("{}/x", partial[0]));
            requests.push(partial[0].rsplit_once('/').unwrap().0.to_string());
            requests.extend(partial);
        }
        assert!(requests.len() > paths.len());
        for request in requests {
            let want = router.at(&request).ok().map(|m| *m.value);
            assert_eq!(pick(&paths, &request), want, "{request}");
        }
    }

    #[test]
    fn picks_the_route_axum_picks() {
        agrees_with_matchit(MEDIA_ROUTES);
        agrees_with_matchit(TRANSCODE_ROUTES);
        agrees_with_matchit(IPTV_ROUTES);
    }

    #[test]
    fn captures_come_back_by_name() {
        let request = ["x".to_string(), "movie".to_string(), "7".to_string()];
        let (path, caps) = match_path(["/x/{kind}/{id}"], &request).unwrap();
        assert_eq!(path, "/x/{kind}/{id}");
        assert_eq!(caps, vec![("kind", "movie"), ("id", "7")]);
    }
}
