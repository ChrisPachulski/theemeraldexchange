//! Who may use each proxied route: one policy per route, stated as data
//! beside what the route is for, and one pure decision over them.
//!
//! The routes are the services' own tables ([`emerald_contracts::routes`]);
//! the `match`es here have no wildcard arm, so a route added to a service
//! does not compile into the gateway until someone states its policy. A
//! [`Cleared`] is the only thing [`super::Proxy::send`] forwards, and only
//! [`clear`] makes one, so no handler can forward without a decision.

use axum::http::Method;
use emerald_contracts::routes::{
    IPTV_ROUTES, IptvRoute, MEDIA_ROUTES, MediaRoute, Method as RouteMethod, Route,
    TRANSCODE_ROUTES, TranscodeRoute,
};

use super::path::Target;
use crate::config::Config;

/// What a caller must present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Called between the servers only: a 404 at the edge, for admins too.
    ServerOnly,
    /// A signed-in member (cookie or linked device).
    Member,
    /// An administrator.
    Admin,
    /// The route's `?t=` stream token, nothing else: the grant that minted it
    /// already applied the section and the cap, and a player sends no cookie.
    Token,
    /// The stream token, else a signed-in member under the route's own
    /// section and cap.
    TokenOrMember,
    /// A long-lived `?t=` naming a member, who is then judged like that
    /// member signed in: the section and cap may have changed since.
    MemberByToken,
}

/// What a content-rating cap does to a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    /// Not playable content (listings carry the rating; the member's own
    /// state; music, photos and books carry none).
    Exempt,
    /// The title named by `{kind}/{id}` must be rated within the cap.
    Title,
    /// The catalog carries no certification: any cap hides it.
    Unrated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub access: Access,
    pub cap: Cap,
    /// The member's policy must allow the live section.
    pub live: bool,
}

const fn policy(access: Access) -> Policy {
    Policy {
        access,
        cap: Cap::Exempt,
        live: false,
    }
}

impl Policy {
    const fn cap(self, cap: Cap) -> Policy {
        Policy { cap, ..self }
    }

    const fn live(self) -> Policy {
        Policy { live: true, ..self }
    }
}

const SERVER_ONLY: Policy = policy(Access::ServerOnly);
const MEMBER: Policy = policy(Access::Member);
const ADMIN: Policy = policy(Access::Admin);
const TITLE: Policy = MEMBER.cap(Cap::Title);
const LIVE: Policy = MEMBER.live();
const LIVE_PLAYBACK: Policy = LIVE.cap(Cap::Unrated);

/// The upstream of a route table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    MediaCore,
    Transcoder,
    Iptv,
}

impl Service {
    pub fn name(self) -> &'static str {
        match self {
            Service::MediaCore => "media-core",
            Service::Transcoder => "transcoder",
            Service::Iptv => "iptv",
        }
    }

    pub fn base(self, config: &Config) -> &str {
        match self {
            Service::MediaCore => &config.media_core_url,
            Service::Transcoder => &config.transcoder_url,
            Service::Iptv => &config.auth.iptv_service_url,
        }
    }
}

/// A route table with a policy for every row.
pub trait Guarded: Copy + PartialEq + std::fmt::Debug + 'static {
    const TABLE: &'static [Route<Self>];
    const SERVICE: Service;
    fn policy(self) -> Policy;
}

impl Guarded for MediaRoute {
    const TABLE: &'static [Route<Self>] = MEDIA_ROUTES;
    const SERVICE: Service = Service::MediaCore;

    fn policy(self) -> Policy {
        use MediaRoute::*;
        match self {
            // The container's own checks.
            Health | Version => SERVER_ONLY,

            // Browsing. Listings show every title with its rating, which the
            // clients' parental gate reads; playing one is what the cap stops.
            ListMovies | GetMovie | ListShows | GetShow | ListShowEpisodes | ListEpisodes
            | GetEpisode => MEMBER,
            ListArtists | ListAlbums | ListTracks => MEMBER,
            ListPhotos | PhotoFile | GetImage | ShowTheme => MEMBER,
            ListAudiobooks | GetAudiobook => MEMBER,
            // Intro and credits offsets for Skip Intro.
            GetMarkers => MEMBER,

            // The member's own watch state and playlists.
            GetWatch | PostWatch | DeleteWatch | NextUp | WatchBulk | DeleteWatchOne => MEMBER,
            ListPlaylists | CreatePlaylist | GetPlaylist | RenamePlaylist | DeletePlaylist
            | AddPlaylistItem | ReorderPlaylist | DeletePlaylistItem => MEMBER,
            // Shared with the household; media-core lets the maker or an
            // admin change one.
            ListCollections | CreateCollection | GetCollection | RenameCollection
            | DeleteCollection | AddCollectionItem | DeleteCollectionItem => MEMBER,
            // Shared subscriptions; media-core lets the subscriber or an
            // admin change one.
            ListPodcasts | AddPodcast | DeletePodcast | RefreshPodcast | ListPodcastEpisodes => {
                MEMBER
            }

            // Room correction: test sound and measurements, no title in them.
            // Everyone reads the household's sessions and profiles;
            // media-core lets the maker or an admin add captures, solve,
            // verify or delete.
            ListRoomSessions | CreateRoomSession | RoomSignal | ListRoomProfiles => MEMBER,
            AddRoomCapture | SolveRoomSession | DeleteRoomSession | DeleteRoomProfile => MEMBER,

            // Playing a title, and its dialogue and scene names.
            PlayGrant | ListSubtitles | SubtitleFile | PreparePictureSubtitles | GetChapters => {
                TITLE
            }
            // Answers with lines of any title. The route that applies the cap to
            // each of them is `/api/search/moments` ([`crate::moments`]).
            SearchMoments => SERVER_ONLY,
            // Writes any member's history. The route that checks whose goes to
            // whom is `/api/admin/import/jellyfin` ([`crate::jellyfin_import`]).
            ImportBackup | ImportWatch => SERVER_ONLY,
            // Where a film's strong moments sit says what is in it.
            GetContentMarks => TITLE,
            // "Missed one" and "Should not have cut", from whoever watched.
            PostContentReport => MEMBER,
            // The bytes: `<video>` sends no cookie cross-origin, so the grant's
            // token stands in.
            StreamFile => policy(Access::TokenOrMember).cap(Cap::Title),
            // Its dialogue, for a `<track>` beside those bytes: the same rule.
            StreamSubtitles | StreamSubtitleTrack => policy(Access::TokenOrMember).cap(Cap::Title),
            // Whether a transcription is running.
            SubtitleJobStatus => MEMBER,

            // No certification at all.
            YoutubeChannels | YoutubeChannelArt | YoutubeVideos | YoutubeThumb => {
                MEMBER.cap(Cap::Unrated)
            }

            // Running the library: expensive jobs, shared metadata, and
            // reports that name files on the server.
            TriggerScan | ScanStatus | RefreshTitle => ADMIN,
            MatchCandidates | FixMatch => ADMIN,
            ListDuplicates | ListLanguageChecks | ListSecondReading | MomentsStatus
            | SubtitleCoverage | GetSubtitleSchedule | PutSubtitleSchedule => ADMIN,
            DownloadSubtitle | TranscribeSubtitle => ADMIN,
            PutMarker | DeleteMarker | MarkerCoverage => ADMIN,
            // What is skipped or muted for everyone, and who reported what.
            PutContentMarks | PostManualMark | DeleteContentMark | ListContentReports => ADMIN,
            // What the detector suggests, and the decisions on it.
            ListReviewFilms | GetTitleReview | PutContentMark | PostReviewed => ADMIN,
        }
    }
}

impl Guarded for TranscodeRoute {
    const TABLE: &'static [Route<Self>] = TRANSCODE_ROUTES;
    const SERVICE: Service = Service::Transcoder;

    fn policy(self) -> Policy {
        use TranscodeRoute::*;
        match self {
            Health | Version => SERVER_ONLY,
            // media-core's calls. Each takes a file path and trusts it.
            Grant | Warm | LangId | Subtext => SERVER_ONLY,
            SubtitlesPrepare | SubtitlesTracks | SubtitlesTrack => SERVER_ONLY,
            // One session's HLS. The title's cap was applied when the session
            // was granted, and the transcoder binds a session to its owner.
            SessionSubtitles | SessionSubtitleTrack => policy(Access::TokenOrMember),
            SessionManifest | SessionSegment | SessionHeartbeat | SessionSeek | SessionStop => {
                policy(Access::TokenOrMember)
            }
            // The caller's own sessions (every session for an admin).
            ListSessions => MEMBER,
        }
    }
}

impl Guarded for IptvRoute {
    const TABLE: &'static [Route<Self>] = IPTV_ROUTES;
    const SERVICE: Service = Service::Iptv;

    fn policy(self) -> Policy {
        use IptvRoute::*;
        match self {
            Healthz => SERVER_ONLY,
            // The gateway's own calls, made as an admin principal.
            InternalRevokeTokens | InternalEraseMember | InternalAvailability => SERVER_ONLY,
            // media-core asks before background work.
            InternalActivity => SERVER_ONLY,

            // Browsing the live section and the member's state in it.
            Categories | ListLive | ListVod | VodDetail | ListSeries | SeriesDetail => LIVE,
            EpgNow | EpgChannel | EpgGrid | EpgSearch => LIVE,
            Favorites | AddFavorite | RemoveFavorite | History | PutHistory => LIVE,

            // Closing one's own streams and revoking one's own playlist links
            // must still work once the section is taken away.
            ListSessions | ReleaseSession => MEMBER,
            ListPlaylistTokens | RevokePlaylistToken => MEMBER,

            // Playback; nothing here carries a certification.
            LiveGrant | CatchupGrant | VodGrant | SeriesGrant => LIVE_PLAYBACK,
            MintPlaylistToken => LIVE_PLAYBACK,
            // An external player refetches the export for up to 90 days.
            PlaylistM3u => policy(Access::MemberByToken).live().cap(Cap::Unrated),
            LiveTs | RemuxManifest | RemuxSeg | CatchupTs | VodBytes | SeriesBytes | Segment => {
                policy(Access::Token)
            }

            // The household's tuner box: its address, scans and channel list.
            ListTuners | AddTuner | DiscoverTuners | TunerScanStatus | TunerScan | TunerLineup
            | RefreshTunerLineup | SetTunerChannel | RemoveTuner => ADMIN,

            // Recordings are live TV; scheduling takes a provider connection
            // and disk from everyone.
            DvrList | DvrGet => LIVE,
            DvrConflicts | DvrRules | DvrRule | DvrRuleUpcoming => LIVE,
            DvrSchedule | DvrEdit | DvrDelete => ADMIN,
            DvrCreateRule | DvrEditRule | DvrDeleteRule | DvrPreviewRule | DvrRuleFromProgramme => {
                ADMIN
            }
            DvrGrant => LIVE_PLAYBACK,
            // Where a recording's ad breaks are, for Skip Ads; offsets only.
            DvrMarkers => LIVE,
            DvrPutMarker | DvrDeleteMarker => ADMIN,
            DvrPlay | DvrWatch => policy(Access::TokenOrMember).live().cap(Cap::Unrated),
        }
    }
}

/// The gateway's own route over media-core: it composes the grant and the
/// stream calls itself, under the same decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackRoute {
    Playback,
}

impl Guarded for PlaybackRoute {
    const TABLE: &'static [Route<Self>] = &[Route {
        id: PlaybackRoute::Playback,
        method: RouteMethod::Post,
        path: "/api/media/playback/{kind}/{id}",
    }];
    const SERVICE: Service = Service::MediaCore;

    fn policy(self) -> Policy {
        match self {
            PlaybackRoute::Playback => TITLE,
        }
    }
}

/// Who is asking, already authenticated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallerKind {
    /// No credential, or one that does not verify.
    Anonymous,
    /// A valid credential of someone who is not (or no longer) a member.
    Revoked,
    Member,
    /// A member whose policy sets a rating cap, however they signed in.
    CappedMember,
    /// An uncapped member through a linked device.
    LinkedDevice,
    /// Any administrator session. Caps and sections never apply.
    Admin,
    /// A stream token bound to this very resource, of a current member.
    TokenHolder,
}

/// The title's certification against the caller's cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rating {
    Within,
    Above,
    /// Unrated, unresolvable, or not looked up: blocked under a cap.
    Unknown,
}

/// Why not; each is one status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deny {
    /// 401
    Unauthenticated,
    /// 401
    AccessRevoked,
    /// 403
    AdminOnly,
    /// 403
    SectionBlocked,
    /// 403
    RatingBlocked,
    /// 404
    NotFound,
}

/// The whole decision. `live` is whether the caller's policy allows the live
/// section. Pure: everything it needs was looked up before.
pub fn decide(policy: Policy, caller: CallerKind, live: bool, title: Rating) -> Result<(), Deny> {
    match caller {
        CallerKind::Anonymous => return Err(Deny::Unauthenticated),
        CallerKind::Revoked => return Err(Deny::AccessRevoked),
        CallerKind::Member
        | CallerKind::CappedMember
        | CallerKind::LinkedDevice
        | CallerKind::Admin
        | CallerKind::TokenHolder => {}
    }
    let token = caller == CallerKind::TokenHolder;
    match policy.access {
        Access::ServerOnly => return Err(Deny::NotFound),
        Access::Token | Access::TokenOrMember if token => return Ok(()),
        _ if token => return Err(Deny::Unauthenticated),
        Access::Token => return Err(Deny::Unauthenticated),
        Access::Admin if caller != CallerKind::Admin => return Err(Deny::AdminOnly),
        Access::Admin | Access::Member | Access::TokenOrMember | Access::MemberByToken => {}
    }
    if caller == CallerKind::Admin {
        return Ok(());
    }
    if policy.live && !live {
        return Err(Deny::SectionBlocked);
    }
    if caller == CallerKind::CappedMember {
        match policy.cap {
            Cap::Exempt => {}
            Cap::Title if title == Rating::Within => {}
            Cap::Title | Cap::Unrated => return Err(Deny::RatingBlocked),
        }
    }
    Ok(())
}

/// The identity a forward acts as.
#[derive(Clone, Debug)]
pub struct Actor {
    pub session: auth::session::Session,
    pub device_id: Option<String>,
    /// A browser's sign-in ([`auth::Principal::login_id`]). It only keeps
    /// playback sessions apart: no decision here reads it.
    pub login_id: Option<String>,
}

/// A request the core allowed: the canonical route it was allowed on, and the
/// identity it was allowed as. Only [`clear`] makes one.
#[derive(Debug)]
pub struct Cleared {
    service: Service,
    method: Method,
    path: String,
    actor: Actor,
}

impl Cleared {
    pub fn service(&self) -> Service {
        self.service
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn actor(&self) -> &Actor {
        &self.actor
    }
}

/// [`decide`] for `target`; an allow is the [`Cleared`] to forward.
pub fn clear<Id: Guarded>(
    target: &Target<Id>,
    actor: Actor,
    caller: CallerKind,
    live: bool,
    title: Rating,
) -> Result<Cleared, Deny> {
    decide(target.id().policy(), caller, live, title)?;
    Ok(Cleared {
        service: Id::SERVICE,
        method: target.method().clone(),
        path: target.path().to_string(),
        actor,
    })
}

#[cfg(test)]
mod tests;
