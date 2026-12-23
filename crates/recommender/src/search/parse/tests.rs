use super::defaults::*;
use super::*;
use Genre::*;

/// A pocket catalog: enough titles and people to exercise every lookup.
struct Fake;

const TITLES: &[(&str, i32, u32, u32)] = &[
    ("Alien", 1979, 117, 14000),
    ("Aliens", 1986, 137, 9000),
    ("The Matrix", 1999, 136, 25000),
    ("Spider-Man", 2002, 121, 18000),
    ("Home Alone", 1990, 103, 11000),
    ("Scary Movie", 2000, 88, 7000),
    ("Jurassic Park", 1993, 127, 16000),
    ("Gone with the Wind", 1939, 233, 4000),
    ("Up", 2009, 96, 20000),
    ("Heat", 1995, 170, 7000),
    ("Old", 2021, 108, 4500),
    ("Thriller", 2018, 87, 60),
    ("Blade Runner 2049", 2017, 164, 13000),
    ("Paddington", 2014, 95, 4000),
    ("Die Hard", 1988, 132, 11000),
    ("Jaws", 1975, 124, 10000),
    ("Short Circuit", 1986, 98, 1500),
    ("Se7en", 1995, 127, 20000),
    ("No Country for Old Men", 2007, 122, 12000),
];

const PEOPLE: &[(&str, bool)] = &[
    ("Tom Hanks", true),
    ("Steven Spielberg", true),
    ("Will Smith", true),
    ("Emma Stone", true),
    ("Bill Murray", true),
    ("Sandra Bullock", true),
    ("Samuel L. Jackson", true),
    ("Dark Night", false),
];

const WORDS: &[&str] = &[
    "tom", "movie", "chefs", "heist", "space", "park", "the", "dark", "night", "about", "will",
    "funny", "comedy", "robot", "love", "stone", "matrix", "story", "kids", "family", "action",
    "bill", "war", "horse", "clowns", "paris", "dog", "alien", "circuit", "short", "home", "alone",
    "wedding", "island",
];

fn title_ref(i: usize, exact: bool) -> TitleRef {
    let (title, year, runtime, votes) = TITLES[i];
    TitleRef {
        doc: i as u32,
        tmdb_id: 1000 + i as i64,
        kind: Kind::Movie,
        title: title.to_string(),
        year: Some(year),
        runtime: Some(runtime),
        votes,
        exact,
    }
}

impl Catalog for Fake {
    fn title(&self, key: &str) -> Option<TitleRef> {
        TITLES
            .iter()
            .position(|t| text::squash(t.0) == key)
            .map(|i| title_ref(i, true))
    }
    fn title_dated(&self, key: &str, year: i32) -> Option<TitleRef> {
        TITLES
            .iter()
            .position(|t| text::squash(t.0) == key && (t.1 - year).abs() <= 1)
            .map(|i| title_ref(i, true))
    }
    fn title_fuzzy(&self, key: &str, year: Option<i32>) -> Option<TitleRef> {
        TITLES
            .iter()
            .position(|t| {
                let k = text::squash(t.0);
                k.len() >= 5
                    && text::edit_distance(&k, key, 1).is_some()
                    && year.is_none_or(|y| (t.1 - y).abs() <= 1)
            })
            .map(|i| title_ref(i, false))
    }
    fn person(&self, key: &str, cued: bool) -> Option<PersonRef> {
        PEOPLE
            .iter()
            .position(|p| text::squash(p.0) == key && (p.1 || cued))
            .map(|i| PersonRef {
                idx: i as u32,
                name: PEOPLE[i].0.to_string(),
            })
    }
    fn person_fuzzy(&self, key: &str) -> Option<PersonRef> {
        PEOPLE
            .iter()
            .position(|p| p.1 && text::edit_distance(&text::squash(p.0), key, 1).is_some())
            .map(|i| PersonRef {
                idx: i as u32,
                name: PEOPLE[i].0.to_string(),
            })
    }
    fn surname(&self, token: &str) -> Option<PersonRef> {
        PEOPLE
            .iter()
            .position(|p| p.1 && text::words(p.0).last().is_some_and(|w| w == token))
            .map(|i| PersonRef {
                idx: i as u32,
                name: PEOPLE[i].0.to_string(),
            })
    }
    fn word_df(&self, token: &str) -> u32 {
        if WORDS.contains(&token) { 500 } else { 0 }
    }
}

const NOW: i32 = 2026;

fn p(q: &str) -> Parsed {
    let members: Vec<String> = ["alex", "sam", "kid"].map(String::from).to_vec();
    parse(
        q,
        &Fake,
        &Context {
            now_year: NOW,
            members: &members,
        },
    )
}

fn runtime(q: &str) -> (Option<u32>, Option<u32>) {
    let r = p(q);
    (r.runtime_min, r.runtime_max)
}

fn years(q: &str) -> (Option<i32>, Option<i32>) {
    let r = p(q);
    (r.year_min, r.year_max)
}

fn leans(r: &Parsed, g: Genre) -> f32 {
    r.lean.iter().find(|(x, _)| *x == g).map_or(0.0, |x| x.1)
}

fn people(r: &Parsed) -> Vec<&str> {
    r.people.iter().map(|p| p.name.as_str()).collect()
}

fn like(r: &Parsed) -> Vec<&str> {
    r.like.iter().map(|t| t.title.as_str()).collect()
}

// ---- the brief's own examples ----------------------------------------------

#[test]
fn funny_under_ninety_unseen() {
    let r = p("something funny under 90 minutes we haven't seen");
    assert_eq!((r.runtime_min, r.runtime_max), (None, Some(89)));
    assert_eq!(r.watched, Some(false));
    // "funny" names comedy as plainly as the genre word does.
    assert_eq!(r.genres, vec![Comedy]);
    assert_eq!(r.watchers, Vec::<String>::new());
    assert_eq!(r.soft, "funny");
    assert_eq!(r.kind, None);
}

#[test]
fn nineties_action_no_horror() {
    let r = p("90s action no horror");
    assert_eq!((r.year_min, r.year_max), (Some(1990), Some(1999)));
    assert_eq!(r.genres, vec![Action]);
    assert_eq!(r.genres_not, vec![Horror]);
    assert_eq!(r.soft, "");
    assert!(r.is_filter_only() || !r.lean.is_empty());
}

#[test]
fn short_animated_movie_for_the_kids() {
    let r = p("short animated movie for the kids");
    assert_eq!(r.runtime_max, Some(SHORT_MAX));
    assert_eq!(r.genres, vec![Animation]);
    assert_eq!(r.kind, Some(Kind::Movie));
    assert_eq!(r.cert_max, Some(1));
    assert_eq!(r.soft, "");
}

#[test]
fn like_alien_but_less_scary() {
    let r = p("like Alien but less scary");
    assert_eq!(like(&r), ["Alien"]);
    assert!(r.genres_not.is_empty(), "less is a lean, not an exclusion");
    assert!(leans(&r, Horror) < 0.0);
    assert_eq!(r.soft, "");
}

#[test]
fn tom_hanks_comedy_from_the_80s_we_own() {
    let r = p("tom hanks comedy from the 80s we own");
    assert_eq!(people(&r), ["Tom Hanks"]);
    assert_eq!(r.genres, vec![Comedy]);
    assert_eq!((r.year_min, r.year_max), (Some(1980), Some(1989)));
    assert_eq!(r.owned, Some(true));
    assert_eq!(r.soft, "");
}

#[test]
fn tv_show_about_chefs() {
    let r = p("tv show about chefs");
    assert_eq!(r.kind, Some(Kind::Tv));
    assert_eq!(r.soft, "chefs");
    assert!(r.keywords.contains(&"chef"));
    assert!(r.genres.is_empty());
}

// ---- runtime -----------------------------------------------------------------

#[test]
fn runtime_ceilings() {
    for (q, max) in [
        ("under 90 minutes", 89),
        ("under 90 min", 89),
        ("under 90mins", 89),
        ("less than 2 hours", 119),
        ("under an hour and a half", 89),
        ("under 1.5 hours", 89),
        ("shorter than two hours", 119),
        ("below 100 minutes", 99),
        ("<100 minutes", 99),
        ("2 hours max", 120),
        ("90 minutes or less", 90),
        ("at most 95 minutes", 95),
        ("no longer than 1h45", 105),
        ("no more than an hour", 60),
        ("up to 2 hrs", 120),
        ("max 100 mins", 100),
        ("ninety minutes tops", 90),
        ("under two and a half hours", 149),
        ("under 2 hours 15 minutes", 134),
        ("under 2h 15m", 134),
        ("something under one hundred minutes", 99),
        ("under a hundred and twenty minutes", 119),
        ("we only have 80 minutes", 80),
        ("under 90 minuts", 89),
        ("under 90 mintues", 89),
        ("less than half an hour", 29),
        ("under a couple of hours", 119),
    ] {
        assert_eq!(runtime(q), (None, Some(max)), "{q}");
    }
}

#[test]
fn runtime_floors_ranges_and_about() {
    assert_eq!(runtime("over 2 hours"), (Some(121), None));
    assert_eq!(runtime("at least 150 minutes"), (Some(150), None));
    assert_eq!(runtime("3 hours or more"), (Some(180), None));
    assert_eq!(runtime("longer than two hours"), (Some(121), None));
    assert_eq!(runtime("between 90 and 120 minutes"), (Some(90), Some(120)));
    assert_eq!(runtime("90 to 120 minutes"), (Some(90), Some(120)));
    assert_eq!(runtime("90-120 min"), (Some(90), Some(120)));
    assert_eq!(runtime("1 to 2 hours"), (Some(60), Some(120)));
    assert_eq!(runtime("about 90 minutes"), (Some(75), Some(100)));
    assert_eq!(runtime("a 90 minute comedy"), (Some(75), Some(100)));
    assert_eq!(runtime("2 hours or so"), (Some(105), Some(130)));
}

#[test]
fn runtime_words() {
    assert_eq!(runtime("something short"), (None, Some(SHORT_MAX)));
    assert_eq!(runtime("a quick comedy"), (None, Some(SHORT_MAX)));
    assert_eq!(runtime("not too long"), (None, Some(NOT_LONG_MAX)));
    assert_eq!(
        runtime("a drama that isn't too long"),
        (None, Some(NOT_LONG_MAX))
    );
    assert_eq!(
        runtime("nothing too long please"),
        (None, Some(NOT_LONG_MAX))
    );
    assert_eq!(runtime("a really long epic"), (Some(LONG_MIN), None));
    assert_eq!(runtime("long movie"), (Some(LONG_MIN), None));
    assert_eq!(p("long movie").kind, Some(Kind::Movie));
    assert_eq!(runtime("short films"), (None, Some(SHORT_FILM_MAX)));
    // An explicit number beats the vague word.
    assert_eq!(runtime("short, under 80 minutes"), (None, Some(79)));
}

#[test]
fn runtime_lookalikes_are_left_alone() {
    assert_eq!(runtime("a short story about a dog"), (None, None));
    assert_eq!(runtime("long distance love story"), (None, None));
    assert_eq!(runtime("90s comedy"), (None, None));
    assert_eq!(runtime("movie with 12 angry jurors"), (None, None));
    assert_eq!(runtime("the 5th wave"), (None, None));
}

#[test]
fn runtime_phrase_leaves_no_residue() {
    assert_eq!(p("comedy that is under 90 minutes long").soft, "");
    assert_eq!(
        p("a heist movie with a runtime of under 2 hours").soft,
        "heist"
    );
    assert_eq!(p("space adventure, 100 minutes max").soft, "space");
}

// ---- years ---------------------------------------------------------------------

#[test]
fn decades() {
    for (q, lo, hi) in [
        ("90s action", 1990, 1999),
        ("1990s action", 1990, 1999),
        ("'90s action", 1990, 1999),
        ("90's action", 1990, 1999),
        ("from the eighties", 1980, 1989),
        ("a nineties comedy", 1990, 1999),
        ("2000s thriller", 2000, 2009),
        ("00s thriller", 2000, 2009),
        ("10s thriller", 2010, 2019),
        ("20s thriller", 2020, 2029),
        ("1920s drama", 1920, 1929),
        ("30s musical", 1930, 1939),
        ("early 90s", 1990, 1993),
        ("mid 80s", 1983, 1986),
        ("late 70s", 1976, 1979),
        ("the late seventies", 1976, 1979),
        ("80s or 90s comedy", 1980, 1999),
        ("from the 80s and 90s", 1980, 1999),
        ("noughties romcom", 2000, 2009),
    ] {
        assert_eq!(years(q), (Some(lo), Some(hi)), "{q}");
    }
}

#[test]
fn year_bounds() {
    assert_eq!(years("before 2000"), (None, Some(1999)));
    assert_eq!(years("pre-2000 sci-fi"), (None, Some(1999)));
    assert_eq!(years("made before 1980"), (None, Some(1979)));
    assert_eq!(years("after 2010"), (Some(2011), None));
    assert_eq!(years("since 2015"), (Some(2015), None));
    assert_eq!(years("2015 or later"), (Some(2015), None));
    assert_eq!(years("from 2015 onwards"), (Some(2015), None));
    assert_eq!(years("from 1994"), (Some(1994), Some(1994)));
    assert_eq!(years("comedy 1994"), (Some(1994), Some(1994)));
    assert_eq!(years("released in 2019"), (Some(2019), Some(2019)));
    assert_eq!(years("between 1990 and 2005"), (Some(1990), Some(2005)));
    assert_eq!(years("1990-2005"), (Some(1990), Some(2005)));
    assert_eq!(years("from 1990 to 2005"), (Some(1990), Some(2005)));
    assert_eq!(years("before the 90s"), (None, Some(1989)));
    assert_eq!(years("after the 80s"), (Some(1990), None));
    assert_eq!(years("up to 2005"), (None, Some(2005)));
    assert_eq!(years("nothing after 1999"), (None, Some(1999)));
}

#[test]
fn recency_words() {
    assert_eq!(years("recent comedy"), (Some(NOW - RECENT_YEARS), None));
    assert_eq!(years("something new"), (Some(NOW - NEW_YEARS), None));
    assert_eq!(years("the latest thrillers"), (Some(NOW - NEW_YEARS), None));
    assert_eq!(years("from the last 10 years"), (Some(NOW - 10), None));
    assert_eq!(years("past decade"), (Some(NOW - 10), None));
    assert_eq!(years("last five years"), (Some(NOW - 5), None));
    assert_eq!(years("this year"), (Some(NOW), None));
    assert_eq!(years("an old western"), (None, Some(OLD_UNTIL)));
    assert_eq!(years("old movies"), (None, Some(OLD_UNTIL)));
    assert_eq!(years("modern horror"), (Some(MODERN_FROM), None));
    // Not eras.
    assert_eq!(years("set in new york"), (None, None));
    assert_eq!(years("for my 8 year old"), (None, None));
    assert_eq!(years("grumpy old man comedy"), (None, None));
    assert_eq!(years("new to us"), (None, None));
    // An explicit decade wins over a vague word.
    assert_eq!(years("old 70s western"), (Some(1970), Some(1979)));
}

// ---- kind, genres, negation ----------------------------------------------------

#[test]
fn kinds() {
    for q in ["a film", "movies", "some flick", "comedy movie"] {
        assert_eq!(p(q).kind, Some(Kind::Movie), "{q}");
    }
    for q in [
        "a series",
        "tv show",
        "tv shows",
        "something to binge",
        "miniseries",
        "a limited series about a heist",
        "sitcom",
        "television",
    ] {
        assert_eq!(p(q).kind, Some(Kind::Tv), "{q}");
    }
    assert_eq!(p("show me a comedy").kind, None);
    assert_eq!(p("not a tv show").kind, Some(Kind::Movie));
    assert_eq!(p("no movies, just series").kind, Some(Kind::Tv));
}

#[test]
fn stated_genres_are_hard() {
    for (q, want) in [
        ("action", vec![Action]),
        ("sci-fi", vec![SciFi]),
        ("sci fi", vec![SciFi]),
        ("scifi", vec![SciFi]),
        ("science fiction", vec![SciFi]),
        ("a western", vec![Western]),
        ("documentaries", vec![Documentary]),
        ("a doc about space", vec![Documentary]),
        ("romcom", vec![Romance, Comedy]),
        ("rom-com", vec![Romance, Comedy]),
        ("romantic comedy", vec![Romance, Comedy]),
        ("crime thriller", vec![Crime, Thriller]),
        ("animated comedy", vec![Animation, Comedy]),
        ("a cartoon", vec![Animation]),
        ("horror comedy", vec![Horror, Comedy]),
        ("musical", vec![Music]),
        ("war movie", vec![War]),
        ("fantasy adventure", vec![Fantasy, Adventure]),
        ("sitcom", vec![Comedy]),
        ("anime", vec![Animation]),
    ] {
        assert_eq!(p(q).genres, want, "{q}");
    }
    assert_eq!(p("anime").langs, vec!["ja"]);
}

#[test]
fn genre_typos() {
    for (q, want) in [
        ("commedy", Comedy),
        ("comdy", Comedy),
        ("horor", Horror),
        ("thiller", Thriller),
        ("docmentary", Documentary),
        ("documentry", Documentary),
        ("animted", Animation),
        ("westren", Western),
        ("mistery", Mystery),
        ("fantsy", Fantasy),
        ("romence", Romance),
    ] {
        assert_eq!(p(q).genres, vec![want], "{q}");
    }
    // Real words the catalog knows are never "repaired" into genres.
    assert!(p("horse").genres.is_empty());
    assert!(p("paris").genres.is_empty());
}

#[test]
fn negation_excludes() {
    for (q, not) in [
        ("no horror", vec![Horror]),
        ("not animated", vec![Animation]),
        ("nothing scary", vec![Horror]),
        ("nothing too scary", vec![Horror]),
        ("not too scary", vec![Horror]),
        ("non-animated", vec![Animation]),
        ("without horror", vec![Horror]),
        ("anything but a western", vec![Western]),
        ("no horror or sci-fi", vec![Horror, SciFi]),
        ("no horror, no romance", vec![Horror, Romance]),
        ("not a documentary", vec![Documentary]),
        ("that isn't a musical", vec![Music]),
        ("I don't want a drama", vec![Drama]),
        ("we hate musicals", vec![Music]),
        ("no cartoons", vec![Animation]),
        ("nothing gory", vec![Horror]),
        ("comedy but not a romcom", vec![Romance]),
        ("no rom coms", vec![Romance]),
        ("skip the horror", vec![Horror]),
        ("except documentaries", vec![Documentary]),
        ("neither horror nor western", vec![Western]),
    ] {
        let r = p(q);
        for g in &not {
            assert!(r.genres_not.contains(g), "{q}: {:?}", r.genres_not);
        }
        for g in &r.genres_not {
            assert!(
                !r.genres.contains(g),
                "{q}: {g:?} both required and excluded"
            );
        }
    }
}

#[test]
fn negation_stops_where_it_should() {
    let r = p("action no horror comedy");
    // "no horror comedy" excludes the compound's genres; action stays.
    assert!(r.genres.contains(&Action));
    let r = p("no horror, something funny instead");
    assert_eq!(r.genres_not, vec![Horror]);
    assert_eq!(r.genres, vec![Comedy]);
    let r = p("not scary but funny");
    assert_eq!(r.genres_not, vec![Horror]);
    assert_eq!(r.genres, vec![Comedy]);
    let r = p("comedy, not too long, no romance");
    assert_eq!(r.genres, vec![Comedy]);
    assert_eq!(r.genres_not, vec![Romance]);
    assert_eq!(r.runtime_max, Some(NOT_LONG_MAX));
    // A negated tone never reaches the embedder.
    assert_eq!(p("nothing scary").soft, "");
    assert_eq!(p("a thriller without gore").soft, "");
}

#[test]
fn unknown_negated_words_become_avoid_terms() {
    let r = p("comedy with no clowns");
    assert_eq!(r.avoid_terms, vec!["clowns"]);
    assert_eq!(r.genres, vec![Comedy]);
    assert_eq!(r.soft, "");
}

#[test]
fn tones_lean_without_filtering() {
    for (q, g) in [
        ("feel-good", Comedy),
        ("heartwarming", Family),
        ("a tearjerker", Drama),
        ("edge of your seat", Thriller),
        ("mind-bending", Mystery),
        ("romantic", Romance),
        ("date night", Romance),
        ("in space", SciFi),
        ("a heist", Crime),
        ("zombies", Horror),
        ("superheroes", Action),
        ("whodunit", Mystery),
        ("magical", Fantasy),
        ("lighthearted", Comedy),
    ] {
        let r = p(q);
        assert!(leans(&r, g) > 0.0, "{q}: {:?}", r.lean);
        assert!(r.genres.is_empty(), "{q}: tone became a hard genre");
        assert!(!r.has_hard_filter(), "{q}");
    }
}

#[test]
fn funny_and_scary_name_their_genres() {
    for q in [
        "something funny",
        "hilarious",
        "make us laugh",
        "funy",
        "hillarious",
    ] {
        assert_eq!(p(q).genres, vec![Comedy], "{q}");
    }
    for q in ["something scary", "creepy", "terrifying"] {
        assert_eq!(p(q).genres, vec![Horror], "{q}");
    }
    assert_eq!(p("spanish-language funny flick").langs, vec!["es"]);
}

#[test]
fn tone_words_stay_in_the_soft_text() {
    assert_eq!(p("something funny").soft, "funny");
    assert_eq!(p("a feel-good movie").soft, "feel good");
    assert_eq!(p("mind-bending sci-fi").soft, "mind bending");
    assert_eq!(p("gritty heist thriller").soft, "gritty heist");
}

#[test]
fn moods_are_not_matched_literally_but_themes_are() {
    let r = p("something funny about a heist");
    assert_eq!(r.soft, "funny heist");
    assert_eq!(r.words, "heist");
    let r = p("scary robot movie");
    assert_eq!(r.soft, "scary robot");
    assert_eq!(r.words, "robot");
    assert_eq!(p("feel-good").words, "");
}

#[test]
fn everyday_words_are_not_misread() {
    // "love" the verb, "family" the subject, "kids" the characters.
    let r = p("something the kids love");
    assert_eq!(leans(&r, Romance), 0.0);
    let r = p("drama about a family in paris");
    assert_eq!(r.cert_max, None);
    assert_eq!(r.genres, vec![Drama]);
    let r = p("movie about kids who find an alien");
    assert_eq!(r.cert_max, None);
    let r = p("crime family saga");
    assert_eq!(r.cert_max, None);
}

// ---- certification -------------------------------------------------------------

#[test]
fn certification_ceilings() {
    for (q, max) in [
        ("PG-13 or under", 2),
        ("pg13 or below", 2),
        ("PG or lower", 1),
        ("rated PG or under", 1),
        ("nothing above PG-13", 2),
        ("up to PG", 1),
        ("PG-13 max", 2),
        ("family friendly", 1),
        ("for the kids", 1),
        ("kid-friendly", 1),
        ("something the whole family can watch", 1),
        ("family movie night", 1),
        ("for my teenager", 2),
        ("nothing R-rated", 2),
        ("no R rated stuff", 2),
        ("not rated R", 2),
        ("TV-14 or under", 2),
        ("G rated", 0),
    ] {
        assert_eq!(p(q).cert_max, Some(max), "{q}");
    }
}

#[test]
fn a_named_rating_is_that_rating() {
    let r = p("a PG-13 action movie");
    assert_eq!((r.cert_min, r.cert_max), (Some(2), Some(2)));
    let r = p("R-rated comedy");
    assert_eq!((r.cert_min, r.cert_max), (Some(3), Some(3)));
    let r = p("rated R");
    assert_eq!((r.cert_min, r.cert_max), (Some(3), Some(3)));
    let r = p("PG-13 or higher");
    assert_eq!((r.cert_min, r.cert_max), (Some(2), None));
    // Bare letters are not ratings.
    let r = p("r kelly documentary");
    assert_eq!(r.cert_max, None);
}

// ---- library and watch state ---------------------------------------------------

#[test]
fn owned_and_not_owned() {
    for q in [
        "comedy we own",
        "in our library",
        "something in my library",
        "that we already have",
        "on the server",
        "on plex",
        "from our collection",
        "action we've got",
        "we already own",
    ] {
        assert_eq!(p(q).owned, Some(true), "{q}");
    }
    for q in [
        "comedy to add",
        "something we don't own",
        "that we don't have yet",
        "not in our library",
        "worth adding",
        "thrillers to download",
        "that isn't in our library",
        "we do not own",
    ] {
        assert_eq!(p(q).owned, Some(false), "{q}");
    }
    assert_eq!(p("a comedy").owned, None);
}

#[test]
fn unwatched_and_rewatch() {
    for q in [
        "we haven't seen",
        "I haven't watched",
        "new to us",
        "that we have not seen yet",
        "havent seen",
        "none of us have seen",
        "we've never seen",
        "never watched",
        "unwatched",
        "that I didn't see",
        "which we haven't watched yet",
        "still need to watch",
        "the kids haven't seen",
        "hasn't seen",
    ] {
        let r = p(&format!("comedy {q}"));
        assert_eq!(r.watched, Some(false), "{q}");
        assert_eq!(r.genres, vec![Comedy], "{q}");
        assert_eq!(r.soft, "", "{q}");
    }
    for q in [
        "to rewatch",
        "we've seen before",
        "watch again",
        "already watched",
    ] {
        assert_eq!(p(&format!("comedy {q}")).watched, Some(true), "{q}");
    }
    assert_eq!(p("a comedy").watched, None);
    // "new" is consumed with the phrase, not read as recency.
    assert_eq!(years("comedy new to us"), (None, None));
}

// ---- language ------------------------------------------------------------------

#[test]
fn languages() {
    assert_eq!(p("french comedy").langs, vec!["fr"]);
    assert_eq!(p("a korean thriller").langs, vec!["ko"]);
    assert_eq!(p("in spanish").langs, vec!["es"]);
    assert_eq!(p("foreign film").langs_not, vec!["en"]);
    assert_eq!(p("something subtitled").langs_not, vec!["en"]);
    assert_eq!(p("no subtitles").langs, vec!["en"]);
    assert_eq!(p("not french").langs_not, vec!["fr"]);
    assert_eq!(p("k-drama").langs, vec!["ko"]);
    assert_eq!(p("k-drama").kind, Some(Kind::Tv));
}

// ---- people --------------------------------------------------------------------

#[test]
fn people_by_full_name() {
    assert_eq!(people(&p("tom hanks comedy")), ["Tom Hanks"]);
    assert_eq!(
        people(&p("something with Sandra Bullock")),
        ["Sandra Bullock"]
    );
    assert_eq!(
        people(&p("directed by steven spielberg")),
        ["Steven Spielberg"]
    );
    assert_eq!(people(&p("will smith action movie")), ["Will Smith"]);
    assert_eq!(
        people(&p("samuel l jackson thriller")),
        ["Samuel L. Jackson"]
    );
    assert_eq!(
        people(&p("bill murray and emma stone")),
        ["Bill Murray", "Emma Stone"]
    );
    assert_eq!(p("with Sandra Bullock").soft, "");
    assert_eq!(p("starring tom hanks").soft, "");
}

#[test]
fn people_typos_and_surnames() {
    assert_eq!(people(&p("tom hancks comedy")), ["Tom Hanks"]);
    assert_eq!(people(&p("sandra bulock romcom")), ["Sandra Bullock"]);
    assert_eq!(people(&p("a spielberg movie")), ["Steven Spielberg"]);
    assert_eq!(people(&p("by spielberg")), ["Steven Spielberg"]);
    assert_eq!(people(&p("spielberg")), ["Steven Spielberg"]);
}

#[test]
fn ordinary_words_are_not_people() {
    // "Dark Night" is an obscure credit: only a cue would make it a person.
    assert!(p("dark night heist").people.is_empty());
    // "stone" is a common word: a bare mention is not Emma Stone.
    assert!(p("a stone age comedy").people.is_empty());
    assert!(p("war horse").people.is_empty());
}

// ---- anchors and titles --------------------------------------------------------

#[test]
fn like_anchors() {
    for (q, want) in [
        ("like alien", "Alien"),
        ("something like the matrix", "The Matrix"),
        ("movies like home alone", "Home Alone"),
        ("similar to jurassic park", "Jurassic Park"),
        ("in the vein of heat", "Heat"),
        ("more like spiderman", "Spider-Man"),
        ("like gone with the wind", "Gone with the Wind"),
        ("like blade runner 2049", "Blade Runner 2049"),
        ("like up but for adults", "Up"),
        ("like the matrx", "The Matrix"),
        ("like jurasic park", "Jurassic Park"),
        ("something like Alien, but funny", "Alien"),
        ("if we liked paddington", "Paddington"),
        ("like se7en", "Se7en"),
    ] {
        assert_eq!(like(&p(q)), [want], "{q}");
    }
    assert_eq!(like(&p("like alien or jaws")), ["Alien", "Jaws"]);
    assert_eq!(like(&p("die hard meets home alone")).len(), 0);
    assert_eq!(like(&p("like alien and funny")), ["Alien"]);
}

#[test]
fn like_is_sometimes_a_verb() {
    assert!(p("we like comedies").like.is_empty());
    assert!(p("i'd like a western").like.is_empty());
    assert!(p("something the kids would like").like.is_empty());
    assert_eq!(p("i'd like a western").genres, vec![Western]);
}

#[test]
fn anchor_modifiers() {
    let r = p("like Alien but funnier");
    assert_eq!(r.genres, vec![Comedy]);
    let r = p("like heat but shorter");
    assert_eq!(r.runtime_max, Some(169));
    let r = p("like alien but newer");
    assert_eq!(r.year_min, Some(1980));
    let r = p("like jurassic park but older");
    assert_eq!(r.year_max, Some(1992));
    let r = p("like alien but not as scary");
    assert!(leans(&r, Horror) < 0.0);
    let r = p("like home alone but animated");
    assert_eq!(r.genres, vec![Animation]);
    let r = p("like alien but no horror");
    assert_eq!(r.genres_not, vec![Horror]);
    let r = p("like the matrix under 2 hours from the 2010s");
    assert_eq!(r.runtime_max, Some(119));
    assert_eq!((r.year_min, r.year_max), (Some(2010), Some(2019)));
}

#[test]
fn known_titles_win_over_their_words() {
    for (q, want) in [
        ("the matrix", "The Matrix"),
        ("matrix", "The Matrix"),
        ("spiderman", "Spider-Man"),
        ("spider man", "Spider-Man"),
        ("Scary Movie", "Scary Movie"),
        ("home alone", "Home Alone"),
        ("short circuit", "Short Circuit"),
        ("no country for old men", "No Country for Old Men"),
        ("old", "Old"),
        ("up", "Up"),
        ("blade runner 2049", "Blade Runner 2049"),
        ("gone with the wind", "Gone with the Wind"),
    ] {
        let r = p(q);
        assert_eq!(
            r.title.as_ref().map(|t| t.title.as_str()),
            Some(want),
            "{q}"
        );
        assert!(!r.has_hard_filter(), "{q}: a title query grew filters");
    }
}

#[test]
fn title_typos_and_titles_with_filters() {
    let t = |q: &str| p(q).title.map(|t| t.title);
    assert_eq!(t("the matrx").as_deref(), Some("The Matrix"));
    assert_eq!(t("jurasic park").as_deref(), Some("Jurassic Park"));
    assert_eq!(t("paddingtn").as_deref(), Some("Paddington"));
    let r = p("jurassic park we own");
    assert_eq!(r.title.map(|t| t.title).as_deref(), Some("Jurassic Park"));
    assert_eq!(r.owned, Some(true));
}

#[test]
fn a_genre_word_that_is_also_an_obscure_title_stays_a_genre() {
    let r = p("thriller");
    assert_eq!(r.genres, vec![Thriller]);
    assert_eq!(r.title, None);
}

// ---- priors, soft text, robustness ---------------------------------------------

#[test]
fn priors() {
    assert_eq!(p("best heist movies").prior, Prior::Acclaim);
    assert_eq!(p("critically acclaimed drama").prior, Prior::Acclaim);
    assert_eq!(p("a popular comedy").prior, Prior::Popular);
    assert_eq!(p("underrated sci-fi").prior, Prior::Obscure);
    assert_eq!(p("hidden gem").prior, Prior::Obscure);
    assert_eq!(p("a comedy").prior, Prior::Default);
    assert_eq!(p("best heist movies").soft, "heist");
}

#[test]
fn only_limits_means_filter_only() {
    for q in [
        "something under 90 minutes",
        "a movie from the 90s",
        "anything we own that we haven't seen",
        "PG or under, not too long",
        "tv shows to add",
    ] {
        let r = p(q);
        assert!(
            r.is_filter_only(),
            "{q}: soft={:?} lean={:?}",
            r.soft,
            r.lean
        );
        assert!(r.has_hard_filter(), "{q}");
    }
}

#[test]
fn soft_text_keeps_plot_words() {
    assert_eq!(
        p("a movie about a robot who falls in love").soft,
        "robot falls love"
    );
    assert_eq!(
        p("show me something about a wedding on an island").soft,
        "wedding island"
    );
    assert_eq!(
        p("can you recommend a good dog movie for tonight").soft,
        "dog"
    );
}

#[test]
fn sloppy_and_odd_input_does_not_panic() {
    for q in [
        "",
        "   ",
        "???",
        "90",
        "s",
        "under",
        "under minutes",
        "like",
        "like but",
        "no",
        "not not not",
        "pg",
        "tv",
        "between and",
        "1990 to",
        "h m s",
        "2h",
        "the",
        "a an the",
        "less",
        "from the",
        "ünder 90 minütes",
        "映画 コメディ",
        "comedy!!! <90 minutes >1980",
        "UNDER 90 MINUTES FUNNY",
        "a\tcomedy\nfrom the 90s",
    ] {
        let _ = p(q);
    }
    let r = p("UNDER 90 MINUTES, FUNNY!!");
    assert_eq!(r.runtime_max, Some(89));
    assert_eq!(r.genres, vec![Comedy]);
    let r = p("comedy!!! <90 minutes >1980");
    assert_eq!(r.runtime_max, Some(89));
}

#[test]
fn long_combined_requests() {
    let r = p(
        "a funny animated movie from the 2010s under 100 minutes that the kids haven't seen and we own",
    );
    assert_eq!(r.genres, vec![Comedy, Animation]);
    assert_eq!(r.kind, Some(Kind::Movie));
    assert_eq!((r.year_min, r.year_max), (Some(2010), Some(2019)));
    assert_eq!(r.runtime_max, Some(99));
    assert_eq!(r.watched, Some(false));
    assert_eq!(r.owned, Some(true));
    assert_eq!(r.soft, "funny");

    let r = p("recent korean thriller series, nothing too gory, to add");
    assert_eq!(r.langs, vec!["ko"]);
    assert_eq!(r.genres, vec![Thriller]);
    assert_eq!(r.kind, Some(Kind::Tv));
    assert_eq!(r.genres_not, vec![Horror]);
    assert_eq!(r.owned, Some(false));
    assert_eq!(r.year_min, Some(NOW - RECENT_YEARS));

    let r = p("tom hanks drama before 2000, PG-13 or under, not too long");
    assert_eq!(people(&r), ["Tom Hanks"]);
    assert_eq!(r.genres, vec![Drama]);
    assert_eq!(r.year_max, Some(1999));
    assert_eq!(r.cert_max, Some(2));
    assert_eq!(r.runtime_max, Some(NOT_LONG_MAX));
    assert_eq!(r.soft, "");
}

#[test]
fn parsed_json_reports_only_what_was_understood() {
    let v = p("90s action no horror under 2 hours").to_json();
    assert_eq!(v["year"], json!({ "min": 1990, "max": 1999 }));
    assert_eq!(v["runtime"], json!({ "min": null, "max": 119 }));
    assert_eq!(v["genres"][0]["name"], "action");
    assert_eq!(v["genres"][0]["ids"], json!([28, 10759]));
    assert_eq!(v["genres_not"][0]["name"], "horror");
    assert!(v.get("kind").is_none());
    assert!(v.get("owned").is_none());
    assert_eq!(p("").to_json(), json!({}));
}

// ---- named members, wrapped titles, long descriptions --------------------------

#[test]
fn named_members_are_the_ones_who_have_not_seen_it() {
    for (q, who) in [
        ("comedy that kid hasn't seen", vec!["kid"]),
        (
            "something cartoon sam and alex both haven't seen, in our library lol",
            vec!["sam", "alex"],
        ),
        ("a western alex hanst watched yet", vec!["alex"]),
        (
            "sth german that neither kid nor sam has seen",
            vec!["kid", "sam"],
        ),
        ("like Alien but that alex hasn't seen", vec!["alex"]),
        ("thrillers not seen by sam", vec!["sam"]),
        ("unwatched by kid and alex", vec!["kid", "alex"]),
        ("drama we haven't seen", vec![]),
        ("new to me (not watched)", vec![]),
    ] {
        let r = p(q);
        assert_eq!(r.watched, Some(false), "{q}");
        assert_eq!(r.watchers, who, "{q}");
        assert!(
            !r.soft.contains("kid") && !r.soft.contains("alex"),
            "{q}: {}",
            r.soft
        );
    }
    // A member's name elsewhere is just a word.
    assert!(p("movie about a kid and his dog").watchers.is_empty());
}

#[test]
fn what_do_we_have_is_not_a_library_filter() {
    assert_eq!(p("what do we have with tom hanks").owned, None);
    assert_eq!(p("do we have any westerns").owned, None);
    assert_eq!(
        p("tom hanks to add to the library (not one we have)").owned,
        Some(false)
    );
    assert_eq!(p("fantasy series from what we own").owned, Some(true));
    assert_eq!(
        p("fairytale films that we don't have yet").owned,
        Some(false)
    );
}

#[test]
fn rating_lists_and_bounds() {
    let r = p("a war movie and pg or g we don't own");
    assert_eq!((r.cert_min, r.cert_max), (None, Some(1)));
    assert_eq!(r.owned, Some(false));
    let r = p("PG-13 or R thriller");
    assert_eq!((r.cert_min, r.cert_max), (Some(2), Some(3)));
    assert_eq!(p("nothing rated higher than PG").cert_max, Some(1));
    assert_eq!(p("rated PG or lower").cert_max, Some(1));
    assert_eq!(p("nothing above pg-13!").cert_max, Some(2));
    assert_eq!(p("below PG-13").cert_max, Some(1));
}

#[test]
fn sloppy_request_words_are_repaired() {
    assert_eq!(p("a war moovie").kind, Some(Kind::Movie));
    assert_eq!(p("spoof moviie").soft, "spoof");
    assert_eq!(p("lookking for soomething under 90 minutes").soft, "");
    assert_eq!(like(&p("filsm similar to Jaws")), ["Jaws"]);
    assert_eq!(p("something sifi < 90 min, in french").genres, vec![SciFi]);
    assert_eq!(p("a geramn docu, but not horror").langs, vec!["de"]);
    assert_eq!(p("no fantasy sttuff").genres_not, vec![Fantasy]);
    assert_eq!(p("fantasy series aftter 2018").year_min, Some(2019));
    // "movie night" is an occasion, not a request for a movie.
    assert_eq!(p("movie night tonight, a 00s docu").kind, None);
    assert_eq!(
        years("movie nighht tonight, a 00s docu"),
        (Some(2000), Some(2009))
    );
}

#[test]
fn wrapped_and_dated_titles() {
    for (q, want) in [
        ("play the matrix", "The Matrix"),
        ("find home alone", "Home Alone"),
        ("is die hard on here", "Die Hard"),
        ("where can i watch paddington", "Paddington"),
        ("that movie called up", "Up"),
        ("jaws movie", "Jaws"),
        ("Heat 1995", "Heat"),
        ("alien from 1979", "Alien"),
        ("jurassic park (1993)", "Jurassic Park"),
        ("blade runner 2049", "Blade Runner 2049"),
        ("a jurasic park (1993)", "Jurassic Park"),
        ("find se7en", "Se7en"),
    ] {
        let r = p(q);
        assert_eq!(
            r.title.as_ref().map(|t| t.title.as_str()),
            Some(want),
            "{q}"
        );
        assert!(!r.has_hard_filter(), "{q}: a title query grew filters");
    }
    // The year has to fit: with no 2015 Heat it stays a year limit, which
    // the 1995 film then fails.
    let r = p("heat 2015");
    assert_eq!((r.year_min, r.year_max), (Some(2015), Some(2015)));
    // A wrapped lexicon word is an ask, not the obscure title of that name.
    assert_eq!(p("find a thriller").title, None);
    assert_eq!(p("find a thriller").genres, vec![Thriller]);
}

#[test]
fn anchors_in_other_shapes() {
    for (q, want) in [
        (
            "just watched home alone and want more of that",
            "Home Alone",
        ),
        (
            "my favorite is die hard, find me similar ones that kid hasn't seen",
            "Die Hard",
        ),
        ("what to watch after jurassic park", "Jurassic Park"),
        ("heat but something else new to me", "Heat"),
        ("films similar to Jaws - under 100 min", "Jaws"),
        ("like alien (1979) but that alex hasn't seen", "Alien"),
        (
            "filsm similar to Jurasic Park (1993) from the 2020s",
            "Jurassic Park",
        ),
        ("in the mood for something like the matrix", "The Matrix"),
    ] {
        let r = p(q);
        assert_eq!(like(&r), [want], "{q}");
        assert_eq!(r.soft, "", "{q}");
    }
    let r = p("filsm similar to Jurasic Park (1993) from the 2020s");
    assert_eq!((r.year_min, r.year_max), (Some(2020), Some(2029)));
    let r = p("my favorite is die hard, find me similar ones that kid hasn't seen");
    assert_eq!(r.watchers, vec!["kid"]);
    let r = p("similar to heat, not too long");
    assert_eq!(r.runtime_max, Some(NOT_LONG_MAX));
}

#[test]
fn a_long_description_has_no_hard_filters() {
    let post = "Trying to remember a horror movie from the 90s. I watched it as a teen on \
                cable around 1996, it was under 90 minutes I think. A family moves into an old \
                house and the kids find a door in the basement. It felt like \
                Home Alone meets The Shining, or \"Jaws\" in a house.";
    let r = p(post);
    assert!(r.descriptive);
    assert!(!r.has_hard_filter(), "{:?}", r.to_json());
    assert!(leans(&r, Horror) > 0.0);
    // The titles it mentions are hints, found by their capitals or quotes.
    assert!(like(&r).contains(&"Home Alone"), "{:?}", like(&r));
    assert!(like(&r).contains(&"Jaws"), "{:?}", like(&r));
    assert!(r.soft.starts_with("Trying to remember"));
    assert!(r.soft.split(' ').count() <= 64);
    assert!(r.words.contains("basement"));
    // A short ask with the same words keeps its limits.
    let r = p("horror movie from the 90s under 90 minutes");
    assert!(!r.descriptive);
    assert_eq!(r.runtime_max, Some(89));
}
