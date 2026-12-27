//! The curated vocabulary of the request parser: TMDB genres under their
//! everyday names, and the tone / mood / theme words people actually type
//! mapped to the genres and TMDB keywords that carry them. Title vectors
//! encode plot, not tone, so "funny" or "feel-good" has to come from here.
//!
//! Hand-written on purpose: it is small, reviewable, and deterministic.

/// A genre as people mean it: any of several TMDB ids (TV folds some movie
/// genres together: 10759 is "Action & Adventure", 10765 "Sci-Fi & Fantasy").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Genre {
    Action,
    Adventure,
    Animation,
    Comedy,
    Crime,
    Documentary,
    Drama,
    Family,
    Fantasy,
    History,
    Horror,
    Music,
    Mystery,
    Romance,
    SciFi,
    Thriller,
    War,
    Western,
    Reality,
    Kids,
    Talk,
    News,
    Soap,
}

use Genre::*;

impl Genre {
    /// The TMDB genre ids that satisfy this genre.
    pub const fn ids(self) -> &'static [u16] {
        match self {
            Action => &[28, 10759],
            Adventure => &[12, 10759],
            Animation => &[16],
            Comedy => &[35],
            Crime => &[80],
            Documentary => &[99],
            Drama => &[18],
            Family => &[10751, 10762],
            Fantasy => &[14, 10765],
            History => &[36],
            Horror => &[27],
            Music => &[10402],
            Mystery => &[9648],
            Romance => &[10749],
            SciFi => &[878, 10765],
            Thriller => &[53],
            War => &[10752, 10768],
            Western => &[37],
            Reality => &[10764],
            Kids => &[10762, 10751],
            Talk => &[10767],
            News => &[10763],
            Soap => &[10766],
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Action => "action",
            Adventure => "adventure",
            Animation => "animation",
            Comedy => "comedy",
            Crime => "crime",
            Documentary => "documentary",
            Drama => "drama",
            Family => "family",
            Fantasy => "fantasy",
            History => "history",
            Horror => "horror",
            Music => "music",
            Mystery => "mystery",
            Romance => "romance",
            SciFi => "sci-fi",
            Thriller => "thriller",
            War => "war",
            Western => "western",
            Reality => "reality",
            Kids => "kids",
            Talk => "talk",
            News => "news",
            Soap => "soap",
        }
    }
}

/// Every TMDB genre id (movie and TV lists), in the order of its bit in a
/// title's genre mask.
pub const GENRE_IDS: [u16; 27] = [
    28, 12, 16, 35, 80, 99, 18, 10751, 14, 36, 27, 10402, 9648, 10749, 878, 10770, 53, 10752, 37,
    10759, 10762, 10763, 10764, 10765, 10766, 10767, 10768,
];

pub fn genre_bit(id: i64) -> u32 {
    GENRE_IDS
        .iter()
        .position(|&g| i64::from(g) == id)
        .map_or(0, |i| 1 << i)
}

pub fn genre_mask(g: Genre) -> u32 {
    g.ids().iter().map(|&id| genre_bit(i64::from(id))).sum()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Kind {
    #[default]
    Movie,
    Tv,
}

impl Kind {
    /// "movie" or "tv", as every catalog table spells it.
    pub fn from_name(name: &str) -> Option<Kind> {
        match name {
            "movie" => Some(Kind::Movie),
            "tv" => Some(Kind::Tv),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Tv => "tv",
        }
    }
}

/// One thing a request can say. `phrases` are folded token sequences; the
/// longest match wins. What it does:
/// - `require`: stated genres, a HARD include (and a hard exclude when negated);
/// - `lean`: genres a tone suggests, soft ranking only, each with a weight
///   ("funny" and "scary" are the exceptions: they name comedy and horror as
///   plainly as the genre words do, so they require them);
/// - `avoid`: what the tone's negation hard-excludes ("nothing scary" drops
///   horror; "not too sad" excludes nothing and only steers ranking);
/// - `keywords`: TMDB keyword names that carry the tone or theme;
/// - `kind`, `langs`, `cert_max`: the filters some words imply ("sitcom",
///   "anime", "family friendly").
/// - `keep`: the phrase also stays in the soft text for the embedder;
/// - `literal`: its words are worth matching literally too. A theme is
///   ("heist", "chefs"); a mood is not: "funny" must not pull in every
///   title with "Funny" in its name.
#[derive(Clone, Copy, Debug)]
pub struct Concept {
    pub phrases: &'static [&'static str],
    pub require: &'static [Genre],
    pub lean: &'static [(Genre, f32)],
    pub avoid: &'static [Genre],
    pub keywords: &'static [&'static str],
    pub kind: Option<Kind>,
    pub langs: &'static [&'static str],
    pub cert_max: Option<u8>,
    pub keep: bool,
    pub literal: bool,
}

const C: Concept = Concept {
    phrases: &[],
    require: &[],
    lean: &[],
    avoid: &[],
    keywords: &[],
    kind: None,
    langs: &[],
    cert_max: None,
    keep: false,
    literal: false,
};
/// A mood: its words go to the embedder only.
const T: Concept = Concept { keep: true, ..C };
/// A theme: its words go to the embedder and the lexical match.
const TH: Concept = Concept {
    keep: true,
    literal: true,
    ..C
};

/// Certification ceilings on the 0-4 scale of [`severity`].
pub const CERT_G: u8 = 0;
pub const CERT_PG: u8 = 1;
pub const CERT_PG13: u8 = 2;
pub const CERT_R: u8 = 3;

/// One 0-4 scale for the movie and TV ladders: the gateway's
/// `parental::severity`, kept identical so a cap means the same thing in
/// search as at playback. Anything off the scale is None (blocked under a cap).
pub fn severity(rating: &str) -> Option<u8> {
    Some(match rating.trim().to_uppercase().as_str() {
        "G" | "TV-Y" | "TV-G" => 0,
        "PG" | "TV-Y7" | "TV-PG" => 1,
        "PG-13" | "TV-14" => 2,
        "R" | "TV-MA" => 3,
        "NC-17" => 4,
        _ => return None,
    })
}

pub const fn severity_label(s: u8) -> &'static str {
    match s {
        0 => "G",
        1 => "PG",
        2 => "PG-13",
        3 => "R",
        _ => "NC-17",
    }
}

#[rustfmt::skip]
pub static CONCEPTS: &[Concept] = &[
    // ---- stated genres: hard filters --------------------------------------
    Concept { phrases: &["action", "action packed", "actioner", "action flick"], require: &[Action], avoid: &[Action], ..C },
    Concept { phrases: &["adventure", "adventures", "adventurous", "swashbuckler", "swashbuckling"], require: &[Adventure], avoid: &[Adventure], ..C },
    Concept { phrases: &["animated", "animation", "cartoon", "cartoons", "animated film", "pixar style"], require: &[Animation], avoid: &[Animation], ..C },
    Concept { phrases: &["comedy", "comedies", "comedic"], require: &[Comedy], avoid: &[Comedy], ..C },
    Concept { phrases: &["crime", "crime drama", "crime story"], require: &[Crime], avoid: &[Crime], ..C },
    Concept { phrases: &["documentary", "documentaries", "doc", "docs", "docu", "documentry", "nonfiction", "non fiction"], require: &[Documentary], avoid: &[Documentary], ..C },
    Concept { phrases: &["drama", "dramas", "dramatic"], require: &[Drama], avoid: &[Drama], ..C },
    Concept { phrases: &["fantasy", "fantasies"], require: &[Fantasy], avoid: &[Fantasy], ..C },
    Concept { phrases: &["historical", "history", "period piece", "period drama", "costume drama"], require: &[History], avoid: &[History], keywords: &["period drama", "historical fiction"], ..C },
    Concept { phrases: &["horror", "horrors", "horror movie", "horror film", "scary movie", "scary movies"], require: &[Horror], avoid: &[Horror], ..C },
    Concept { phrases: &["musical", "musicals", "music", "music movie", "music film", "music flick", "music stuff", "music movies", "music films"], require: &[Music], avoid: &[Music], keywords: &["musical"], ..C },
    Concept { phrases: &["mystery", "mysteries"], require: &[Mystery], avoid: &[Mystery], ..C },
    Concept { phrases: &["romance", "romances", "love story", "love stories", "romantic", "romantical", "romantic movie", "romantic film", "romantic drama"], require: &[Romance], avoid: &[Romance], ..C },
    Concept { phrases: &["sci fi", "scifi", "science fiction", "sf", "sci fy", "syfy", "sifi", "scify", "si fi", "sy fy", "sci fic"], require: &[SciFi], avoid: &[SciFi], ..C },
    Concept { phrases: &["thriller", "thrillers", "suspense", "suspenseful", "suspense movie", "suspense film", "thriler", "thrillr"], require: &[Thriller], avoid: &[Thriller], ..C },
    Concept { phrases: &["war movie", "war film", "war movies", "war films", "war drama", "war story", "war"], require: &[War], avoid: &[War], ..C },
    Concept { phrases: &["western", "westerns"], require: &[Western], avoid: &[Western], keywords: &["western", "cowboy"], ..C },
    Concept { phrases: &["reality tv", "reality show", "reality shows", "reality"], require: &[Reality], avoid: &[Reality], kind: Some(Kind::Tv), ..C },
    Concept { phrases: &["talk show", "talk shows", "late night show"], require: &[Talk], avoid: &[Talk], kind: Some(Kind::Tv), ..C },
    Concept { phrases: &["soap opera", "soap operas", "soap", "telenovela"], require: &[Soap], avoid: &[Soap], kind: Some(Kind::Tv), ..C },
    // Compound genres.
    Concept { phrases: &["romcom", "rom com", "romcoms", "rom coms", "romantic comedy", "romantic comedies"], require: &[Romance, Comedy], avoid: &[Romance], keywords: &["romantic comedy", "romcom"], ..C },
    Concept { phrases: &["dramedy", "dramedies", "comedy drama"], require: &[Comedy, Drama], ..C },
    Concept { phrases: &["action comedy", "action comedies"], require: &[Action, Comedy], ..C },
    Concept { phrases: &["horror comedy", "horror comedies"], require: &[Horror, Comedy], ..C },
    Concept { phrases: &["sitcom", "sitcoms"], require: &[Comedy], kind: Some(Kind::Tv), keywords: &["sitcom"], ..C },
    Concept { phrases: &["docuseries", "docu series", "documentary series"], require: &[Documentary], kind: Some(Kind::Tv), ..C },
    Concept { phrases: &["anime"], require: &[Animation], avoid: &[Animation], langs: &["ja"], keywords: &["anime"], ..C },
    Concept { phrases: &["k drama", "kdrama", "kdramas", "k dramas", "korean drama", "korean dramas"], require: &[Drama], kind: Some(Kind::Tv), langs: &["ko"], ..C },
    Concept { phrases: &["bollywood"], langs: &["hi"], keywords: &["bollywood"], ..C },

    // ---- kind -------------------------------------------------------------
    Concept { phrases: &["movie", "movies", "film", "films", "flick", "flicks", "feature film", "motion picture", "moive", "movei", "mvoie", "flim", "movi", "muvie", "fiml", "fillm", "flik", "flic", "feature", "features", "feature length", "picture", "pictures", "pic", "cinema", "talkie", "movy", "movis", "flims", "moives", "big screen", "big screen title", "theatrical", "theatrical feature", "theatrical release", "standalone film", "standalone", "full length", "full length feature", "feature length title", "one sitting feature", "one sitting", "single feature", "silver screen"], kind: Some(Kind::Movie), ..C },
    Concept { phrases: &["tv show", "tv shows", "tv series", "series", "show", "shows", "tv", "television", "miniseries", "mini series", "limited series", "to binge", "binge", "bingeable", "binge worthy", "tv programme", "tv program", "box set", "seasons", "episodes", "season", "episode", "seris", "serie", "sereis", "seires", "shwo", "tvshow", "tv sho", "t v", "t v show", "t v series", "telly", "teevee", "television show", "television series", "tv serial", "serial", "programme", "program", "tv drama", "boxset", "multi season", "episodic", "streaming series", "tv showw", "showw", "sries", "telly series", "telly show", "small screen", "small screen series", "with seasons", "multi episode"], kind: Some(Kind::Tv), ..C },

    // ---- audience ---------------------------------------------------------
    Concept { phrases: &["for the kids", "for kids", "for my kids", "for our kids", "for the children", "for children", "kid friendly", "kids friendly", "child friendly", "for little ones", "for the little ones", "for toddlers", "for a toddler", "kids movie", "kids movies", "kids film", "childrens movie", "childrens film", "kids show", "kids shows", "childrens show", "with the kids", "with my kids", "with our kids", "with kids", "the kids can watch", "kids can watch", "suitable for kids", "suitable for children", "ok for kids", "okay for kids", "safe for kids", "for young kids", "for small kids", "for young children", "for the grandkids", "kiddie", "kids", "childrens"], require: &[Family], avoid: &[Family], lean: &[(Animation, 0.5)], cert_max: Some(CERT_PG), ..C },
    Concept { phrases: &["family friendly", "family movie", "family film", "family movies", "family films", "family night", "family movie night", "for the whole family", "for the family", "whole family", "all ages", "for all ages", "family show", "family viewing", "for family night", "the whole family can watch", "family"], require: &[Family], avoid: &[Family], lean: &[(Animation, 0.3), (Adventure, 0.3), (Comedy, 0.3)], cert_max: Some(CERT_PG), ..C },
    Concept { phrases: &["for teens", "for teenagers", "for a teenager", "for my teen", "for my teenager", "for our teen", "for our teenager", "teen friendly", "for tweens"], cert_max: Some(CERT_PG13), keywords: &["teenager", "high school", "coming of age"], ..C },
    Concept { phrases: &["clean", "nothing inappropriate", "nothing rude", "no swearing", "no nudity", "no sex"], cert_max: Some(CERT_PG13), ..C },

    // ---- language ---------------------------------------------------------
    Concept { phrases: &["french", "french language", "in french", "french speaking", "francophone", "en francais", "francais", "from france", "french made"], langs: &["fr"], ..C },
    Concept { phrases: &["german", "german language", "in german", "german speaking", "auf deutsch", "deutsch", "from germany", "german made"], langs: &["de"], ..C },
    Concept { phrases: &["spanish", "spanish language", "in spanish", "spanish speaking", "en espanol", "espanol", "hispanic", "castellano"], langs: &["es"], ..C },
    Concept { phrases: &["italian", "italian language", "in italian", "italian speaking", "italiano", "from italy", "in italiano"], langs: &["it"], ..C },
    Concept { phrases: &["japanese", "japanese language", "in japanese", "japanese speaking", "from japan", "nihongo"], langs: &["ja"], ..C },
    Concept { phrases: &["korean", "korean language", "in korean", "korean speaking", "from korea", "from south korea", "south korean"], langs: &["ko"], ..C },
    Concept { phrases: &["chinese", "mandarin", "in chinese", "chinese language", "in mandarin"], langs: &["zh"], ..C },
    Concept { phrases: &["hindi", "in hindi", "indian", "hindi language", "from india"], langs: &["hi"], ..C },
    Concept { phrases: &["cantonese", "in cantonese", "hong kong"], langs: &["cn"], ..C },
    Concept { phrases: &["russian", "in russian", "russian language"], langs: &["ru"], ..C },
    Concept { phrases: &["hebrew", "in hebrew", "israeli"], langs: &["he"], ..C },
    Concept { phrases: &["persian", "farsi", "iranian", "in persian", "in farsi"], langs: &["fa"], ..C },
    Concept { phrases: &["finnish", "in finnish"], langs: &["fi"], ..C },
    Concept { phrases: &["czech", "in czech"], langs: &["cs"], ..C },
    Concept { phrases: &["hungarian", "in hungarian"], langs: &["hu"], ..C },
    Concept { phrases: &["indonesian", "in indonesian"], langs: &["id"], ..C },
    Concept { phrases: &["vietnamese", "in vietnamese"], langs: &["vi"], ..C },
    Concept { phrases: &["ukrainian", "in ukrainian"], langs: &["uk"], ..C },
    Concept { phrases: &["romanian", "in romanian"], langs: &["ro"], ..C },
    Concept { phrases: &["tagalog", "filipino", "in tagalog"], langs: &["tl"], ..C },
    Concept { phrases: &["tamil", "in tamil"], langs: &["ta"], ..C },
    Concept { phrases: &["telugu", "in telugu"], langs: &["te"], ..C },
    Concept { phrases: &["swedish", "in swedish"], langs: &["sv"], ..C },
    Concept { phrases: &["danish", "in danish"], langs: &["da"], ..C },
    Concept { phrases: &["norwegian", "in norwegian"], langs: &["no"], ..C },
    Concept { phrases: &["scandinavian", "nordic", "scandi"], langs: &["sv", "da", "no", "nb", "fi", "is"], ..C },
    Concept { phrases: &["portuguese", "brazilian", "in portuguese", "portuguese language", "from brazil"], langs: &["pt"], ..C },
    Concept { phrases: &["dutch", "in dutch"], langs: &["nl"], ..C },
    Concept { phrases: &["polish", "in polish"], langs: &["pl"], ..C },
    Concept { phrases: &["turkish", "in turkish"], langs: &["tr"], ..C },
    Concept { phrases: &["thai", "in thai"], langs: &["th"], ..C },
    Concept { phrases: &["arabic", "in arabic"], langs: &["ar"], ..C },
    Concept { phrases: &["english", "english language", "in english", "no subtitles", "without subtitles", "not subtitled", "nothing subtitled"], langs: &["en"], ..C },

    // ---- tone and mood: soft ----------------------------------------------
    Concept { phrases: &["funny", "hilarious", "laugh", "laughs", "a laugh", "good laugh", "laugh out loud", "makes us laugh", "make us laugh", "make me laugh", "humorous", "humourous", "comical", "amusing", "witty", "silly", "goofy", "funnier", "funniest", "giggle", "side splitting", "funy", "funnny", "hillarious", "hilarius"], require: &[Comedy], avoid: &[Comedy], keywords: &["hilarious", "slapstick comedy", "absurd", "buddy comedy"], ..T },
    Concept { phrases: &["lighthearted", "light hearted", "light", "easy watch", "easy watching", "easygoing", "fun", "breezy", "nothing heavy", "nothing too heavy", "not too heavy", "not heavy", "nothing serious", "nothing too serious", "not too serious", "carefree", "playful", "cheerful", "upbeat"], lean: &[(Comedy, 0.8), (Family, 0.3), (Romance, 0.2), (Adventure, 0.2)], keywords: &["lighthearted", "amused", "playful", "cheerful"], ..T },
    Concept { phrases: &["feel good", "feelgood", "uplifting", "heartwarming", "heart warming", "wholesome", "sweet", "charming", "cozy", "cosy", "comforting", "comfort watch", "comfort movie", "cheer me up", "cheer us up", "pick me up", "happy", "joyful", "warm", "hopeful", "optimistic", "delightful"], lean: &[(Comedy, 0.6), (Family, 0.5), (Romance, 0.4), (Drama, 0.2), (Music, 0.2)], keywords: &["feel-good", "heartwarming", "inspirational", "friendship", "hopeful", "joyful", "comforting", "cheerful", "optimistic"], ..T },
    Concept { phrases: &["inspiring", "inspirational", "motivational", "motivating", "triumphant", "underdog", "underdog story"], lean: &[(Drama, 0.6), (History, 0.2)], keywords: &["inspirational", "underdog", "based on true story", "biography", "sports", "overcoming adversity"], ..T },
    Concept { phrases: &["scary", "frightening", "terrifying", "creepy", "spooky", "chilling", "freaky", "horrifying", "nightmare fuel", "nightmares", "jump scares", "jump scare", "scarier", "scariest", "eerie", "unsettling", "disturbing", "scarry", "scarey", "frightning"], require: &[Horror], lean: &[(Thriller, 0.3)], avoid: &[Horror], keywords: &["supernatural", "haunted house", "ghost", "demon", "monster", "slasher", "scary", "frightened"], ..T },
    Concept { phrases: &["gory", "gore", "bloody", "blood and guts", "splatter", "slasher", "slashers", "graphic"], lean: &[(Horror, 1.0)], avoid: &[Horror], keywords: &["gore", "slasher", "splatter", "blood", "body horror"], ..T },
    Concept { phrases: &["violent", "violence", "brutal", "gritty", "hard hitting", "ultraviolent"], lean: &[(Action, 0.5), (Crime, 0.6), (Thriller, 0.5)], keywords: &["violence", "brutality", "revenge", "gangster"], ..T },
    Concept { phrases: &["dark", "bleak", "grim", "twisted", "sinister", "moody", "noirish", "darker"], lean: &[(Thriller, 0.6), (Crime, 0.5), (Drama, 0.3), (Mystery, 0.3), (Horror, 0.2)], keywords: &["dark comedy", "neo-noir", "psychological thriller", "nihilism", "bleak", "ominous"], ..T },
    Concept { phrases: &["sad", "tearjerker", "tear jerker", "weepy", "weepie", "cry", "good cry", "make me cry", "makes you cry", "heartbreaking", "heart wrenching", "emotional", "moving", "touching", "bittersweet", "melancholy", "tragic", "depressing", "sadder", "poignant"], lean: &[(Drama, 1.0), (Romance, 0.3)], keywords: &["tragedy", "grief", "loss of loved one", "terminal illness", "death", "tragic love", "sadness", "melancholy", "bittersweet"], ..T },
    Concept { phrases: &["date night", "for date night", "love", "lovey dovey", "swoony", "passionate", "valentines", "valentines day"], lean: &[(Romance, 1.0), (Comedy, 0.2)], keywords: &["romance", "love", "falling in love", "romantic", "love triangle"], ..T },
    Concept { phrases: &["exciting", "thrilling", "edge of your seat", "edge of my seat", "edge of our seats", "tense", "gripping", "nail biting", "nail biter", "intense", "adrenaline", "pulse pounding", "high octane", "fast paced", "white knuckle", "nonstop", "non stop", "explosive", "explosions"], lean: &[(Thriller, 0.9), (Action, 0.8), (Crime, 0.2), (Mystery, 0.2)], keywords: &["suspense", "suspenseful", "chase", "explosion", "tense", "intense", "race against time"], ..T },
    Concept { phrases: &["mind bending", "mindbending", "mind blowing", "trippy", "twisty", "twist ending", "plot twist", "plot twists", "big twist", "twists", "mindfuck", "puzzle", "cerebral", "brainy", "keeps you guessing", "makes you think", "make you think", "thought provoking", "thinker", "smart", "clever", "intelligent", "philosophical", "heady", "surreal"], lean: &[(SciFi, 0.6), (Mystery, 0.7), (Thriller, 0.6), (Drama, 0.2)], keywords: &["plot twist", "twist ending", "surrealism", "alternate reality", "time loop", "nonlinear timeline", "dream", "philosophy", "mind bending", "psychological thriller", "simulated reality", "thought-provoking", "existentialism"], ..T },
    Concept { phrases: &["weird", "quirky", "offbeat", "strange", "bizarre", "oddball", "absurd", "absurdist", "kooky", "wacky", "zany", "eccentric", "whimsical"], lean: &[(Comedy, 0.6), (Fantasy, 0.3)], keywords: &["absurd", "surrealism", "quirky", "eccentric", "dark comedy", "whimsical", "absurdism"], ..T },
    Concept { phrases: &["epic", "sweeping", "grand", "spectacle", "larger than life"], lean: &[(Adventure, 0.8), (Fantasy, 0.4), (History, 0.5), (War, 0.4), (Action, 0.4), (Drama, 0.2)], keywords: &["epic", "battle", "sword and sandal", "ancient world"], ..T },
    Concept { phrases: &["slow burn", "slow", "quiet", "meditative", "contemplative", "atmospheric", "arthouse", "art house", "artsy", "arty", "indie", "independent"], lean: &[(Drama, 0.8), (Mystery, 0.2)], keywords: &["independent film", "slow burn", "atmospheric", "meditative", "art house"], ..T },
    Concept { phrases: &["raunchy", "crude", "gross out", "dirty", "naughty", "stoner", "rude", "outrageous", "irreverent"], lean: &[(Comedy, 1.0)], keywords: &["stoner", "crude humor", "sex comedy", "raunchy", "gross out comedy", "teen comedy"], ..T },
    Concept { phrases: &["satire", "satirical", "parody", "spoof", "spoofs", "mockumentary", "send up", "deadpan", "dry humor", "dry humour", "dark comedy", "black comedy", "dark humor", "dark humour"], lean: &[(Comedy, 1.0)], keywords: &["satire", "parody", "spoof", "mockumentary", "dark comedy", "political satire", "black comedy", "deadpan"], ..T },
    Concept { phrases: &["slapstick", "physical comedy", "screwball"], lean: &[(Comedy, 1.0)], keywords: &["slapstick comedy", "screwball comedy", "slapstick"], ..T },
    Concept { phrases: &["nostalgic", "nostalgia", "throwback", "retro"], lean: &[(Comedy, 0.2), (Family, 0.2), (Drama, 0.2)], keywords: &["nostalgia", "nostalgic", "coming of age", "1980s"], ..T },
    Concept { phrases: &["relaxing", "calm", "calming", "soothing", "chill", "chilled", "mellow", "laid back", "low stakes", "gentle", "to unwind", "unwind", "background"], lean: &[(Comedy, 0.5), (Family, 0.3), (Documentary, 0.3), (Romance, 0.3)], keywords: &["nature", "slice of life", "friendship", "relaxing", "calm"], ..T },
    Concept { phrases: &["magical", "enchanting", "fairy tale", "fairytale", "fairy tales", "wizards", "wizard", "witches", "witch", "magic", "dragons", "dragon", "elves", "sorcery", "mythical", "swords and sorcery"], lean: &[(Fantasy, 1.0), (Adventure, 0.3), (Family, 0.2)], keywords: &["magic", "fairy tale", "wizard", "witch", "dragon", "sorcery", "mythology", "sword and sorcery", "elves"], ..TH },

    // ---- themes: soft, mostly keywords --------------------------------------
    Concept { phrases: &["space", "outer space", "in space", "spaceship", "spaceships", "astronaut", "astronauts", "space travel", "space opera", "galaxy", "interstellar", "planets", "space exploration"], lean: &[(SciFi, 1.0), (Adventure, 0.2)], keywords: &["space", "spacecraft", "astronaut", "space travel", "space opera", "outer space", "space station", "space mission", "planet", "nasa"], ..TH },
    Concept { phrases: &["aliens", "alien invasion", "extraterrestrial", "extraterrestrials", "ufo", "ufos", "first contact"], lean: &[(SciFi, 1.0)], keywords: &["alien", "alien invasion", "extraterrestrial", "ufo", "first contact", "alien life-form"], ..TH },
    Concept { phrases: &["time travel", "time traveling", "time travelling", "time machine", "time loop", "time traveler", "time travellers", "groundhog day style"], lean: &[(SciFi, 0.8)], keywords: &["time travel", "time loop", "time machine", "time traveler"], ..TH },
    Concept { phrases: &["robots", "robot", "ai", "artificial intelligence", "androids", "android", "cyborg", "cyborgs", "cyberpunk"], lean: &[(SciFi, 1.0)], keywords: &["robot", "artificial intelligence (a.i.)", "artificial intelligence", "android", "cyborg", "cyberpunk"], ..TH },
    Concept { phrases: &["dystopian", "dystopia", "post apocalyptic", "postapocalyptic", "apocalypse", "apocalyptic", "end of the world", "after the apocalypse"], lean: &[(SciFi, 0.8), (Thriller, 0.2)], keywords: &["dystopia", "post-apocalyptic future", "apocalypse", "end of the world", "survival"], ..TH },
    Concept { phrases: &["superhero", "superheroes", "super hero", "super heroes", "comic book", "comic books", "marvel", "dc comics", "caped"], lean: &[(Action, 0.6), (SciFi, 0.3), (Adventure, 0.4), (Fantasy, 0.2)], keywords: &["superhero", "based on comic", "super power", "marvel cinematic universe (mcu)", "dc extended universe (dceu)", "superhero team"], ..TH },
    Concept { phrases: &["heist", "heists", "robbery", "bank robbery", "caper", "con artist", "con artists", "con men", "thieves", "burglary", "the big score"], lean: &[(Crime, 1.0), (Thriller, 0.4)], keywords: &["heist", "robbery", "bank robbery", "con artist", "thief", "caper", "bank heist", "con man"], ..TH },
    Concept { phrases: &["spy", "spies", "espionage", "secret agent", "secret agents", "undercover", "cia", "mi6", "james bond style"], lean: &[(Thriller, 0.7), (Action, 0.6)], keywords: &["spy", "espionage", "secret agent", "cia", "undercover", "secret service", "mi6"], ..TH },
    Concept { phrases: &["detective", "detectives", "whodunit", "whodunnit", "murder mystery", "murder mysteries", "sleuth", "private eye", "investigation", "cold case"], lean: &[(Mystery, 1.0), (Crime, 0.7)], keywords: &["detective", "whodunit", "murder", "murder mystery", "investigation", "private detective", "amateur detective", "police detective"], ..TH },
    Concept { phrases: &["noir", "film noir", "neo noir", "hard boiled", "hardboiled"], lean: &[(Crime, 1.0), (Mystery, 0.6), (Thriller, 0.5)], keywords: &["film noir", "neo-noir", "femme fatale", "private detective"], ..TH },
    Concept { phrases: &["gangster", "gangsters", "mob", "mafia", "mobster", "mobsters", "organized crime", "organised crime", "cartel", "drug lord", "crime family"], lean: &[(Crime, 1.0), (Drama, 0.3)], keywords: &["gangster", "mafia", "organized crime", "mobster", "drug cartel", "drug lord", "crime family"], ..TH },
    Concept { phrases: &["serial killer", "serial killers", "true crime", "murderer", "killer"], lean: &[(Crime, 0.8), (Thriller, 0.8), (Mystery, 0.3)], keywords: &["serial killer", "true crime", "murder", "psychopath", "killer"], ..TH },
    Concept { phrases: &["courtroom", "legal", "lawyer", "lawyers", "trial", "legal drama", "attorney"], lean: &[(Drama, 0.8), (Crime, 0.3)], keywords: &["courtroom", "lawyer", "trial", "court case", "courtroom drama", "legal drama", "attorney"], ..TH },
    Concept { phrases: &["zombie", "zombies", "undead", "walking dead"], lean: &[(Horror, 0.8)], keywords: &["zombie", "zombie apocalypse", "undead"], ..TH },
    Concept { phrases: &["vampire", "vampires", "werewolf", "werewolves", "dracula"], lean: &[(Horror, 0.7), (Fantasy, 0.4)], keywords: &["vampire", "werewolf", "dracula"], ..TH },
    Concept { phrases: &["ghost", "ghosts", "haunted", "haunted house", "haunting", "paranormal", "supernatural", "possession", "exorcism", "poltergeist"], lean: &[(Horror, 0.8), (Mystery, 0.2), (Fantasy, 0.2)], keywords: &["ghost", "haunted house", "haunting", "paranormal", "supernatural", "possession", "exorcism", "paranormal activity"], ..TH },
    Concept { phrases: &["monster", "monsters", "creature feature", "kaiju", "giant monster", "creature"], lean: &[(Horror, 0.5), (SciFi, 0.5), (Action, 0.2)], keywords: &["monster", "kaiju", "creature", "giant monster"], ..TH },
    Concept { phrases: &["dinosaur", "dinosaurs", "dinos", "prehistoric"], lean: &[(Adventure, 0.5), (SciFi, 0.4)], keywords: &["dinosaur", "prehistoric", "tyrannosaurus rex", "prehistoric creature"], ..TH },
    Concept { phrases: &["true story", "based on a true story", "true stories", "real story", "real events", "based on real events", "real life", "biopic", "biopics", "biography", "biographical", "based on real life"], lean: &[(Drama, 0.6), (History, 0.6)], keywords: &["based on true story", "biography", "based on real events", "historical figure", "based on memoir or autobiography"], ..TH },
    Concept { phrases: &["christmas", "xmas", "holiday movie", "holiday film", "festive", "santa", "holidays"], lean: &[(Family, 0.5), (Comedy, 0.4), (Romance, 0.2)], keywords: &["christmas", "holiday", "santa claus", "christmas eve", "holiday season", "christmas party"], ..TH },
    Concept { phrases: &["halloween", "spooky season"], lean: &[(Horror, 0.7), (Fantasy, 0.2)], keywords: &["halloween", "witch", "ghost"], ..TH },
    Concept { phrases: &["coming of age", "growing up", "high school", "teen", "teens", "teenage", "teenagers", "prom", "college", "campus"], lean: &[(Drama, 0.5), (Comedy, 0.5)], keywords: &["coming of age", "high school", "teenager", "teen movie", "adolescence", "college", "teen comedy", "prom"], ..TH },
    Concept { phrases: &["road trip", "road movie", "on the road", "cross country"], lean: &[(Comedy, 0.4), (Adventure, 0.5), (Drama, 0.3)], keywords: &["road trip", "road movie", "journey"], ..TH },
    Concept { phrases: &["survival", "stranded", "lost at sea", "wilderness", "castaway", "shipwreck", "survive"], lean: &[(Adventure, 0.7), (Thriller, 0.5), (Drama, 0.3)], keywords: &["survival", "wilderness", "stranded", "shipwreck", "castaway", "deserted island"], ..TH },
    Concept { phrases: &["disaster", "disaster movie", "earthquake", "tsunami", "volcano", "tornado", "catastrophe", "natural disaster"], lean: &[(Action, 0.6), (Thriller, 0.5), (SciFi, 0.2)], keywords: &["disaster", "natural disaster", "earthquake", "tsunami", "volcano", "tornado", "disaster movie", "catastrophe"], ..TH },
    Concept { phrases: &["sports", "sport", "sports movie", "athlete", "athletes", "football", "baseball", "basketball", "soccer", "boxing", "hockey", "olympics", "racing", "tennis", "golf", "wrestling"], lean: &[(Drama, 0.5), (Comedy, 0.2)], keywords: &["sports", "sport", "american football", "baseball", "basketball", "football (soccer)", "boxing", "ice hockey", "olympic games", "car race", "tennis", "underdog", "sports team", "golf", "wrestling"], ..TH },
    Concept { phrases: &["martial arts", "kung fu", "karate", "fighting", "fight scenes", "samurai", "ninja", "ninjas"], lean: &[(Action, 1.0)], keywords: &["martial arts", "kung fu", "karate", "samurai", "ninja", "fight", "hand to hand combat"], ..TH },
    Concept { phrases: &["car chase", "car chases", "cars", "street racing", "fast cars", "racing cars"], lean: &[(Action, 0.8)], keywords: &["car race", "car chase", "street race", "racing", "car", "race car driver"], ..TH },
    Concept { phrases: &["cooking", "chef", "chefs", "food", "foodie", "restaurant", "restaurants", "kitchen", "baking", "culinary", "cook", "cooks"], keywords: &["chef", "cooking", "restaurant", "food", "cook", "kitchen", "baking", "cuisine", "gourmet", "culinary", "cooking competition", "bakery"], ..TH },
    Concept { phrases: &["band", "bands", "musician", "musicians", "rock band", "singer", "singers", "concert", "rock and roll", "rock n roll", "jazz", "hip hop", "rapper", "pop star"], lean: &[(Music, 1.0), (Drama, 0.2)], keywords: &["musician", "rock band", "singer", "concert", "music", "band", "rock 'n' roll", "jazz", "hip-hop", "rapper", "pop star", "songwriter"], ..TH },
    Concept { phrases: &["dance", "dancing", "dancers", "ballet", "dancer"], lean: &[(Music, 0.6), (Drama, 0.3), (Romance, 0.3)], keywords: &["dance", "dancing", "ballet", "dancer", "dance competition"], ..TH },
    Concept { phrases: &["animals", "animal", "dog", "dogs", "puppy", "cat", "cats", "horse", "horses", "pets", "pet", "talking animals", "wildlife", "nature"], lean: &[(Family, 0.6), (Adventure, 0.2), (Documentary, 0.2)], keywords: &["dog", "animal", "cat", "horse", "pet", "talking animal", "wildlife", "nature", "human animal relationship", "anthropomorphism"], ..TH },
    Concept { phrases: &["pirate", "pirates", "treasure", "treasure hunt", "treasure hunting", "swashbuckling adventure", "lost treasure"], lean: &[(Adventure, 1.0), (Action, 0.3)], keywords: &["pirate", "treasure", "treasure hunt", "swashbuckler", "treasure map"], ..TH },
    Concept { phrases: &["cowboy", "cowboys", "wild west", "old west", "gunslinger", "gunslingers", "outlaws"], lean: &[(Western, 1.0)], keywords: &["cowboy", "wild west", "gunslinger", "outlaw", "sheriff"], ..TH },
    Concept { phrases: &["revenge", "vengeance", "payback", "vigilante", "avenging"], lean: &[(Action, 0.6), (Thriller, 0.6), (Crime, 0.4)], keywords: &["revenge", "vigilante", "vengeance", "retribution"], ..TH },
    Concept { phrases: &["prison", "jail", "prison break", "prison escape", "inmates", "behind bars"], lean: &[(Drama, 0.5), (Crime, 0.6), (Thriller, 0.3)], keywords: &["prison", "prison escape", "prisoner", "jail", "prison break", "escape from prison"], ..TH },
    Concept { phrases: &["political", "politics", "president", "white house", "election", "conspiracy", "whistleblower", "journalism", "journalist", "journalists", "newspaper"], lean: &[(Drama, 0.6), (Thriller, 0.5), (History, 0.2)], keywords: &["politics", "political thriller", "president", "conspiracy", "journalism", "journalist", "election", "whistleblower", "white house", "newspaper", "corruption"], ..TH },
    Concept { phrases: &["world war", "ww2", "wwii", "world war 2", "world war ii", "world war two", "second world war", "ww1", "wwi", "vietnam", "soldiers", "soldier", "military", "army", "navy", "battlefield", "combat"], lean: &[(War, 1.0), (History, 0.4), (Drama, 0.3), (Action, 0.2)], keywords: &["world war ii", "world war i", "vietnam war", "soldier", "military", "army", "battle", "war", "combat", "u.s. army", "navy"], ..TH },
    Concept { phrases: &["medieval", "knights", "knight", "king arthur", "middle ages", "castle", "castles", "vikings", "viking", "gladiator", "gladiators", "ancient rome", "ancient greece", "sword fighting", "swords"], lean: &[(Adventure, 0.6), (History, 0.5), (Action, 0.4), (Fantasy, 0.2)], keywords: &["medieval", "knight", "middle ages", "castle", "viking", "gladiator", "ancient rome", "ancient greece", "sword fight", "king arthur", "sword"], ..TH },
    Concept { phrases: &["friendship", "friends", "buddy", "buddies", "buddy movie", "buddy cop", "best friends", "bromance"], lean: &[(Comedy, 0.5), (Drama, 0.2)], keywords: &["friendship", "buddy", "buddy cop", "best friend", "buddy comedy", "male friendship", "female friendship"], ..TH },
    Concept { phrases: &["wedding", "weddings", "bride", "bridesmaids", "marriage", "getting married"], lean: &[(Comedy, 0.5), (Romance, 0.7)], keywords: &["wedding", "bride", "marriage", "bridesmaid", "wedding planner"], ..TH },
    Concept { phrases: &["strong female lead", "female lead", "female led", "woman lead", "women led", "heroine", "girl power", "female protagonist", "strong women", "strong woman"], keywords: &["female protagonist", "strong woman", "woman director", "heroine", "female hero", "girl power"], ..TH },
    Concept { phrases: &["video game", "video games", "gamer", "gamers", "gaming", "virtual reality"], lean: &[(SciFi, 0.4), (Action, 0.4), (Adventure, 0.4)], keywords: &["video game", "based on video game", "virtual reality", "gamer"], ..TH },
    Concept { phrases: &["based on a book", "based on a novel", "book adaptation", "adapted from a book", "based on the book", "literary adaptation", "from a novel"], keywords: &["based on novel or book", "based on young adult novel", "based on short story"], ..TH },
    Concept { phrases: &["hacker", "hackers", "hacking", "computers", "tech", "silicon valley", "startup", "internet"], lean: &[(Thriller, 0.4), (SciFi, 0.3), (Drama, 0.3)], keywords: &["hacker", "hacking", "computer", "technology", "internet", "silicon valley", "cyber"], ..TH },
    Concept { phrases: &["ocean", "sea", "underwater", "submarine", "sharks", "shark", "sailing", "deep sea", "mermaid", "mermaids"], lean: &[(Adventure, 0.6), (Thriller, 0.2)], keywords: &["ocean", "sea", "underwater", "submarine", "shark", "sailing", "shark attack", "mermaid"], ..TH },
    Concept { phrases: &["school", "teacher", "teachers", "classroom", "boarding school", "students"], lean: &[(Drama, 0.4), (Comedy, 0.4)], keywords: &["school", "teacher", "high school", "boarding school", "student", "classroom"], ..TH },
    Concept { phrases: &["hospital", "doctor", "doctors", "medical", "medical drama", "surgeon", "surgeons", "nurse", "nurses"], lean: &[(Drama, 0.8)], keywords: &["hospital", "doctor", "medical drama", "surgeon", "nurse", "medicine"], ..TH },
    Concept { phrases: &["cop", "cops", "police", "police procedural", "fbi", "procedural"], lean: &[(Crime, 1.0), (Drama, 0.2), (Action, 0.3), (Mystery, 0.3)], keywords: &["police", "cop", "fbi", "police procedural", "detective", "police officer", "fbi agent"], ..TH },
    Concept { phrases: &["workplace", "office", "coworkers", "corporate", "wall street", "business", "finance"], lean: &[(Comedy, 0.4), (Drama, 0.4)], keywords: &["workplace", "office", "workplace comedy", "corporate", "wall street", "business", "finance", "stock market"], ..TH },
];

/// "less X", "not as X", "funnier": comparative forms after a `"like <title>"`
/// anchor map to the same concepts; these are the ones whose base form is not
/// obvious from stripping "-er".
pub static COMPARATIVES: &[(&str, &str)] = &[
    ("funnier", "funny"),
    ("scarier", "scary"),
    ("darker", "dark"),
    ("sadder", "sad"),
    ("lighter", "lighthearted"),
    ("sillier", "silly"),
    ("gorier", "gory"),
    ("bloodier", "bloody"),
    ("creepier", "creepy"),
    ("goofier", "goofy"),
    ("weirder", "weird"),
    ("smarter", "smart"),
    ("happier", "happy"),
    ("sweeter", "sweet"),
    ("cozier", "cozy"),
    ("grittier", "gritty"),
    ("tenser", "tense"),
    ("slower", "slow"),
    ("cleaner", "clean"),
    ("more violent", "violent"),
    ("more romantic", "romantic"),
];

/// Words that steer the quality / popularity prior rather than the topic.
#[rustfmt::skip]
pub static ACCLAIM: &[&str] = &[
    "best", "top rated", "highly rated", "high rated", "well rated", "well reviewed", "acclaimed",
    "critically acclaimed", "award winning", "oscar winning", "oscar winner", "oscar winners",
    "masterpiece", "masterpieces", "greatest", "great", "must see", "must watch", "essential",
    "really good", "actually good", "good", "excellent", "amazing", "awesome", "brilliant",
    "fantastic", "classic", "classics", "all time", "of all time", "iconic", "legendary",
    "beloved", "crowd pleaser", "crowd pleasing", "favorite", "favourite", "favorites",
    "favourites",
];
#[rustfmt::skip]
pub static POPULAR: &[&str] = &[
    "popular", "blockbuster", "blockbusters", "famous", "well known", "mainstream",
    "everyone has seen", "big budget", "trending", "smash hit",
];
#[rustfmt::skip]
pub static OBSCURE: &[&str] = &[
    "underrated", "hidden gem", "hidden gems", "obscure", "lesser known", "little known",
    "overlooked", "under the radar", "underseen", "forgotten", "cult classic", "cult classics",
    "deep cut", "deep cuts", "off the beaten path", "nobody has heard of", "sleeper hit",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_genre_id_has_a_bit() {
        for c in CONCEPTS {
            for g in c
                .require
                .iter()
                .chain(c.avoid)
                .chain(c.lean.iter().map(|(g, _)| g))
            {
                assert_ne!(genre_mask(*g), 0, "{g:?}");
                assert_eq!(genre_mask(*g).count_ones() as usize, g.ids().len());
            }
        }
    }

    #[test]
    fn phrases_are_folded_tokens_and_unique() {
        let mut seen = std::collections::HashMap::new();
        for (i, c) in CONCEPTS.iter().enumerate() {
            for p in c.phrases {
                assert_eq!(
                    crate::search::text::words(p).join(" "),
                    *p,
                    "phrase {p:?} is not in folded token form"
                );
                if let Some(prev) = seen.insert(*p, i) {
                    panic!("phrase {p:?} is in concepts {prev} and {i}");
                }
            }
        }
    }

    #[test]
    fn severity_matches_the_gateway_ladder() {
        assert_eq!(severity("pg-13"), Some(2));
        assert_eq!(severity(" TV-MA "), Some(3));
        assert_eq!(severity("NR"), None);
        assert_eq!(severity(""), None);
    }
}
