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
        // As the index ranks: same length first, then the better known.
        (0..TITLES.len())
            .filter(|&i| {
                let k = text::squash(TITLES[i].0);
                k.len() >= 5
                    && text::edit_distance(&k, key, 1).is_some()
                    && year.is_none_or(|y| (TITLES[i].1 - y).abs() <= 1)
            })
            .min_by_key(|&i| {
                let k = text::squash(TITLES[i].0);
                (k.len().abs_diff(key.len()), std::cmp::Reverse(TITLES[i].3))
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
    assert_eq!(r.genres, vec![Animation, Family]);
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
    assert_eq!(runtime("about 90 minutes"), (Some(70), Some(95)));
    // With no word either way a length is a ceiling.
    assert_eq!(runtime("a 90 minute comedy"), (None, Some(90)));
    assert_eq!(runtime("2 hours or so"), (Some(100), Some(125)));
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
        let only_kind = Parsed {
            kind: None,
            ..r.clone()
        };
        assert!(
            !only_kind.has_hard_filter(),
            "{q}: a title query grew filters"
        );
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
        let only_kind = Parsed {
            kind: None,
            ..r.clone()
        };
        assert!(
            !only_kind.has_hard_filter(),
            "{q}: a title query grew filters"
        );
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

// ---- paraphrase sweeps: every way we could think of to say each limit ---------
//
// A limit the parser misses is a title the member did not ask for, so these
// lists are long on purpose and grow whenever a new phrasing turns up.

/// Record a mismatch instead of stopping at it, so one run shows every
/// phrasing a sweep gets wrong.
fn same<T: PartialEq + std::fmt::Debug>(bad: &mut Vec<String>, q: &str, got: T, want: T) {
    if got != want {
        bad.push(format!("{q:?}: got {got:?}, want {want:?}"));
    }
}

fn report(bad: Vec<String>) {
    assert!(bad.is_empty(), "{} misread:\n{}", bad.len(), bad.join("\n"));
}

#[test]
fn owned_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "a comedy we own",
        "comedy that we own",
        "comedies we already own",
        "a comedy i own",
        "comedy from what we own",
        "comedy out of what we own",
        "a comedy that's in our library",
        "comedy in the library",
        "comedy from our library",
        "comedy in my library",
        "library only: a comedy",
        "comedy, library titles only",
        "comedy from the collection",
        "a comedy in our collection",
        "comedy out of our collection",
        "something off the shelf, a comedy",
        "comedy on our shelf",
        "comedy on the server",
        "comedy on plex",
        "comedy that's on our plex already",
        "comedy on the nas",
        "comedy that we already have",
        "comedy we've got",
        "comedy we've already got",
        "comedies that we have",
        "a comedy, one we have",
        "comedy from the stuff we have",
        "comedy among the movies we have",
        "something we have already, comedy",
        "owned comedies",
        "comedy that is owned",
        "already owned comedy",
        "comedy of ours",
        "a comedy that's ours",
        "comedy from our own collection",
        "comedy that is already in the library",
        "comedy sitting in our library",
        "comedy from the libary",
        "comedy in our colection",
        "comedy already downloaded",
        "comedy from our stash",
        "comedy in the catalog",
        "comedy that we possess",
        "comedy which we own",
        "comedy we currently own",
        "comedy we do own",
        "comedy, has to be in our library",
        "only comedies in our library pls",
    ] {
        let r = p(q);
        same(&mut bad, q, r.owned, Some(true));
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn not_owned_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "a comedy we don't own",
        "comedy that we do not own",
        "comedy we don't own yet",
        "comedy we don't have",
        "comedy that we don't have yet",
        "comedy we do not have",
        "comedy we haven't got",
        "comedy not in our library",
        "comedy that isn't in our library",
        "comedy that's not in the library yet",
        "comedy not yet in our library",
        "comedy not already in the library",
        "comedy missing from our library",
        "comedy we're missing",
        "comedy outside our library",
        "comedy that's not in our collection",
        "comedy not in the collection",
        "comedy not on plex",
        "comedy not on the server",
        "comedy to add",
        "comedy to add to the library",
        "comedy to add to our collection",
        "comedy worth adding",
        "a comedy we should add",
        "comedy we could add",
        "let's add a comedy",
        "comedy to download",
        "comedy to request",
        "comedy to buy",
        "comedy to grab",
        "comedy to acquire",
        "comedy for the wishlist",
        "comedy new to our library",
        "comedy new to the collection",
        "comedy for the library",
        "not owned comedy",
        "unowned comedies",
        "comedy we never owned",
        "comedy (not one we have)",
        "comedy, not something we own",
        "comedy that isn't ours",
        "comedy nothing we own",
        "comedy we lack",
        "comedy we don't already own",
        "comedy we don't already have",
        "comedy that we still need to add",
        "comedy we don't possess",
        "comedy absent from our library",
        "comedy thats not in our libary",
        "comedy not in my library",
        "new additions: a comedy",
    ] {
        let r = p(q);
        same(&mut bad, q, r.owned, Some(false));
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn ownership_lookalikes() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "a comedy",
        "do we have any comedies",
        "what do we have with tom hanks",
        "we have 90 minutes, a comedy",
        "we have kids over, a comedy",
        "comedy set in a library",
        "comedy about a man who has to get home",
        "a comedy to get inspired",
        "home alone",
    ] {
        same(&mut bad, q, p(q).owned, None);
    }
    report(bad);
}

#[test]
fn unwatched_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "comedy we haven't seen",
        "comedy we have not seen",
        "comedy we haven't watched",
        "comedy we havent seen yet",
        "comedy i haven't seen",
        "comedy that we have never seen",
        "comedy we never watched",
        "comedy we've never seen before",
        "comedy we didn't see",
        "comedy we did not watch",
        "comedy not seen yet",
        "comedy not watched",
        "comedy not yet watched",
        "unwatched comedy",
        "unseen comedies",
        "comedy that's new to us",
        "comedy new to me",
        "comedy new for us",
        "a comedy none of us have seen",
        "comedy nobody has seen",
        "comedy no one has watched",
        "comedy we still need to watch",
        "comedy we've yet to see",
        "comedy we are yet to watch",
        "comedy which we haven't seen",
        "comedy we havnt seen",
        "comedy we hvent seen",
        "comedy we hasnt watched",
        "comedy we haven't caught",
        "comedy we haven't gotten to",
        "comedy for a first watch",
        "comedy (not watched)",
        "comedy we ain't seen",
    ] {
        let r = p(q);
        same(&mut bad, q, r.watched, Some(false));
        same(&mut bad, q, r.genres, vec![Comedy]);
        same(&mut bad, q, r.watchers.is_empty(), true);
    }
    for (q, who) in [
        ("comedy sam hasn't seen", vec!["sam"]),
        ("comedy that sam has not seen", vec!["sam"]),
        ("comedy kid hasn't watched yet", vec!["kid"]),
        ("comedy alex never saw", vec!["alex"]),
        ("comedy sam and kid haven't seen", vec!["sam", "kid"]),
        ("comedy neither sam nor alex has seen", vec!["sam", "alex"]),
        ("comedy unseen by alex", vec!["alex"]),
        ("comedy not watched by kid or sam", vec!["kid", "sam"]),
        ("comedy that alex hasnt seen", vec!["alex"]),
        ("comedy sam didn't see", vec!["sam"]),
        ("comedy new to sam", vec!["sam"]),
        ("comedy that would be new for kid", vec!["kid"]),
    ] {
        let r = p(q);
        same(&mut bad, q, r.watched, Some(false));
        same(
            &mut bad,
            q,
            r.watchers.iter().map(String::as_str).collect(),
            who,
        );
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn runtime_ceiling_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, max) in [
        ("comedy under 100", 99),
        ("comedy less than 100", 99),
        ("comedy max 100", 100),
        ("comedy runtime under 100", 99),
        ("comedy <100", 99),
        ("comedy <= 100 minutes", 100),
        ("comedy under 1:45", 104),
        ("comedy no longer than 1:30", 90),
        ("comedy under 2h", 119),
        ("comedy 2h max", 120),
        ("comedy max 2h", 120),
        ("comedy two hours at most", 120),
        ("comedy within 2 hours", 120),
        ("comedy inside 2 hours", 119),
        ("comedy, keep it under 2 hours", 119),
        ("comedy not longer than 2 hours", 120),
        ("comedy 2 hours or shorter", 120),
        ("comedy an hour and a half tops", 90),
        ("comedy under an hr", 59),
        ("comedy under 1 hr 30", 89),
        ("comedy under 1 hour 30 minutes", 89),
        ("comedy under 90m", 89),
        ("comedy 90 min max", 90),
        ("comedy 90 minutes maximum", 90),
        ("comedy at most 90 mins", 90),
        ("comedy up to 90 minutes", 90),
        ("comedy nothing over 90 minutes", 90),
        ("comedy that runs under 90 minutes", 89),
        ("comedy with a runtime under 90 minutes", 89),
        ("comedy lasting less than 90 minutes", 89),
        ("comedy below 90 minutes", 89),
        ("comedy shorter than 90 minutes", 89),
        ("comedy fewer than 90 minutes", 89),
        ("comedy not over 90 minutes", 90),
        ("comedy no more than 90 minutes long", 90),
        ("comedy 90 minutes or under", 90),
        ("comedy 90 minutes or less", 90),
        ("comedy 90 mins or shorter", 90),
        ("we only have 90 minutes, a comedy", 90),
        ("we've only got an hour and a half for a comedy", 90),
        ("comedy that fits in 90 minutes", 90),
        ("short comedy", SHORT_MAX),
        ("a quick comedy", SHORT_MAX),
        ("brief comedy", SHORT_MAX),
        ("comedy on the short side", SHORT_MAX),
        ("comedy, not too long", NOT_LONG_MAX),
        ("comedy that isn't too long", NOT_LONG_MAX),
        ("comedy nothing too long", NOT_LONG_MAX),
        ("comedy that doesn't drag", NOT_LONG_MAX),
        ("comedy under ninety minutes", 89),
        ("comedy under one hundred minutes", 99),
        ("comedy under two and a half hours", 149),
    ] {
        let r = p(q);
        same(
            &mut bad,
            q,
            (r.runtime_min, r.runtime_max),
            (None, Some(max)),
        );
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn runtime_floor_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, min) in [
        ("comedy over 2 hours", 121),
        ("comedy more than 2 hours", 121),
        ("comedy longer than 2 hours", 121),
        ("comedy at least 2 hours", 120),
        ("comedy 2 hours or more", 120),
        ("comedy 2 hours or longer", 120),
        ("comedy 2 hours plus", 120),
        ("comedy 2h+", 120),
        ("comedy 150+ minutes", 150),
        ("comedy 2.5 hrs or more", 150),
        ("comedy minimum 2 hours", 120),
        ("comedy no shorter than 2 hours", 120),
        ("comedy nothing under 2 hours", 120),
        ("comedy over 120", 121),
        ("comedy at least 150", 150),
        ("a long comedy", LONG_MIN),
        ("comedy, a long one", LONG_MIN),
        ("long comedy series", LONG_MIN),
        ("something long, a comedy", LONG_MIN),
        ("a really long comedy", LONG_MIN),
        ("lengthy comedy", LONG_MIN),
        ("comedy >2 hours", 121),
        ("comedy >= 2 hours", 120),
    ] {
        let r = p(q);
        same(
            &mut bad,
            q,
            (r.runtime_min, r.runtime_max),
            (Some(min), None),
        );
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    // Idioms with "long" in them are not about length.
    for q in [
        "long distance romance",
        "a long lost brother",
        "the long goodbye",
        "all night long",
    ] {
        same(&mut bad, q, p(q).runtime_min, None);
    }
    report(bad);
}

#[test]
fn year_ceiling_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, max) in [
        ("comedy before 1990", 1989),
        ("comedy pre-1990", 1989),
        ("comedy pre 1990", 1989),
        ("comedy prior to 1990", 1989),
        ("comedy older than 1990", 1989),
        ("comedy earlier than 1990", 1989),
        ("comedy made before 1990", 1989),
        ("comedy released before 1990", 1989),
        ("comedy that came out before 1990", 1989),
        ("comedy from before 1990", 1989),
        ("comedy b4 1990", 1989),
        ("comedy < 1990", 1989),
        ("comedy 1990 or earlier", 1990),
        ("comedy 1990 or older", 1990),
        ("comedy 1990 and earlier", 1990),
        ("comedy 1990 or before", 1990),
        ("comedy up to 1990", 1990),
        ("comedy until 1990", 1990),
        ("comedy till 1990", 1990),
        ("comedy through 1990", 1990),
        ("comedy no later than 1990", 1990),
        ("comedy no newer than 1990", 1990),
        ("comedy not newer than 1990", 1990),
        ("comedy nothing after 1990", 1990),
        ("comedy nothing newer than 1990", 1990),
        ("comedy not after 1990", 1990),
        ("comedy 1990 at the latest", 1990),
        ("comedy before the 90s", 1989),
        ("comedy pre-90s", 1989),
        ("comedy older than the 90s", 1989),
        ("comedy from before the nineties", 1989),
        ("comedy 80s or earlier", 1989),
        ("comedy 80s or older", 1989),
        ("comedy from the 80s and earlier", 1989),
        ("comedy the eighties or before", 1989),
        ("comedy up to the 80s", 1989),
        ("comedy no later than the 80s", 1989),
        ("old comedy", OLD_UNTIL),
        ("an older comedy", OLD_UNTIL),
        ("comedy oldies", OLD_UNTIL),
    ] {
        let r = p(q);
        same(&mut bad, q, (r.year_min, r.year_max), (None, Some(max)));
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn year_floor_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, min) in [
        ("comedy after 2010", 2011),
        ("comedy post-2010", 2011),
        ("comedy post 2010", 2011),
        ("comedy newer than 2010", 2011),
        ("comedy later than 2010", 2011),
        ("comedy made after 2010", 2011),
        ("comedy released after 2010", 2011),
        ("comedy that came out after 2010", 2011),
        ("comedy > 2010", 2011),
        ("comedy since 2010", 2010),
        ("comedy 2010 or later", 2010),
        ("comedy 2010 or newer", 2010),
        ("comedy 2010 and later", 2010),
        ("comedy 2010 onwards", 2010),
        ("comedy 2010 onward", 2010),
        ("comedy 2010 and up", 2010),
        ("comedy 2010+", 2010),
        ("comedy from 2010 on", 2010),
        ("comedy from 2010 onwards", 2010),
        ("comedy starting 2010", 2010),
        ("comedy not before 2010", 2010),
        ("comedy no earlier than 2010", 2010),
        ("comedy nothing before 2010", 2010),
        ("comedy nothing older than 2010", 2010),
        ("comedy not older than 2010", 2010),
        ("comedy made since 2010", 2010),
        ("comedy after the 90s", 2000),
        ("comedy post-90s", 2000),
        ("comedy since the 90s", 1990),
        ("comedy 90s or later", 1990),
        ("comedy 90s or newer", 1990),
        ("comedy 90s onwards", 1990),
        ("comedy from the 90s on", 1990),
        ("comedy the nineties and later", 1990),
        ("comedy from the last 10 years", NOW - 10),
        ("comedy of the past decade", NOW - 10),
        ("comedy from the past 5 years", NOW - 5),
        ("recent comedy", NOW - RECENT_YEARS),
        ("a new comedy", NOW - NEW_YEARS),
        ("the latest comedy", NOW - NEW_YEARS),
    ] {
        let r = p(q);
        same(&mut bad, q, (r.year_min, r.year_max), (Some(min), None));
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn year_span_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, lo, hi) in [
        ("comedy from the 90s", 1990, 1999),
        ("90s comedy", 1990, 1999),
        ("comedy 90s era", 1990, 1999),
        ("comedy of the nineties", 1990, 1999),
        ("comedy, 1990s", 1990, 1999),
        ("a '90s comedy", 1990, 1999),
        ("comedy made in the 90s", 1990, 1999),
        ("comedy from 1995", 1995, 1995),
        ("comedy released in 1995", 1995, 1995),
        ("1995 comedy", 1995, 1995),
        ("comedy 1990-1999", 1990, 1999),
        ("comedy 1990 to 1999", 1990, 1999),
        ("comedy between 1990 and 1999", 1990, 1999),
        ("comedy from 1990 through 1999", 1990, 1999),
        ("comedy made between 1990 and 1999", 1990, 1999),
        ("comedy from 1990 until 1999", 1990, 1999),
        ("comedy 80s or 90s", 1980, 1999),
        ("comedy from the 80s to the 90s", 1980, 1999),
        ("comedy after 1990 but before 2000", 1991, 1999),
        ("comedy since 1990, nothing after 1999", 1990, 1999),
    ] {
        let r = p(q);
        same(&mut bad, q, (r.year_min, r.year_max), (Some(lo), Some(hi)));
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn genre_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, want) in [
        ("something funny", vec![Comedy]),
        ("a funny one", vec![Comedy]),
        ("good laughs", vec![Comedy]),
        ("a comedic film", vec![Comedy]),
        ("humorous flick", vec![Comedy]),
        ("comedies", vec![Comedy]),
        ("a dark comedy", vec![Comedy]),
        ("black comedy", vec![Comedy]),
        ("a spooky one", vec![Horror]),
        ("scary flick", vec![Horror]),
        ("horror flick", vec![Horror]),
        ("something creepy", vec![Horror]),
        ("frightening film", vec![Horror]),
        ("romantic film", vec![Romance]),
        ("something romantic", vec![Romance]),
        ("a love story", vec![Romance]),
        ("romance flick", vec![Romance]),
        ("suspenseful film", vec![Thriller]),
        ("a suspense movie", vec![Thriller]),
        ("thrillers", vec![Thriller]),
        ("a murder mystery", vec![Mystery]),
        ("mysteries", vec![Mystery]),
        ("true crime", vec![Crime]),
        ("crime drama", vec![Crime, Drama]),
        ("legal drama", vec![Drama]),
        ("period drama", vec![History, Drama]),
        ("war drama", vec![War, Drama]),
        ("a music movie", vec![Music]),
        ("musicals", vec![Music]),
        ("cartoons", vec![Animation]),
        ("an animated one", vec![Animation]),
        ("animation", vec![Animation]),
        ("a docu", vec![Documentary]),
        ("docs", vec![Documentary]),
        ("non-fiction", vec![Documentary]),
        ("sci-fi", vec![SciFi]),
        ("sifi", vec![SciFi]),
        ("science-fiction", vec![SciFi]),
        ("fantasy flick", vec![Fantasy]),
        ("a western", vec![Western]),
        ("war films", vec![War]),
        ("historical film", vec![History]),
        ("history", vec![History]),
        ("an adventure", vec![Adventure]),
        ("action flick", vec![Action]),
        ("action-comedy", vec![Action, Comedy]),
        ("a rom-com", vec![Romance, Comedy]),
        ("family film", vec![Family]),
        ("a kids movie", vec![Family]),
        ("something for the kids", vec![Family]),
        ("family friendly", vec![Family]),
    ] {
        let r = p(q);
        same(&mut bad, q, r.genres, want);
    }
    report(bad);
}

#[test]
fn genre_exclusion_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "drama, no horror",
        "drama not horror",
        "drama but not horror",
        "drama but no horror",
        "drama and no horror",
        "drama without horror",
        "drama without any horror",
        "drama, nothing horror",
        "drama except horror",
        "drama excluding horror",
        "drama other than horror",
        "drama minus the horror",
        "drama, skip horror",
        "drama, avoid horror",
        "drama, hold the horror",
        "drama, leave out horror",
        "drama, anything but horror",
        "drama, we hate horror",
        "drama, not into horror",
        "drama, can't stand horror",
        "drama, sick of horror",
        "drama, tired of horror",
        "drama, no more horror",
        "drama, not another horror",
        "drama, horror-free",
        "drama, horror excluded",
        "drama, horror is out",
        "drama that isn't horror",
        "drama that is not a horror",
        "drama which isn't horror",
        "drama, just not horror",
        "drama, as long as it's not horror",
        "drama, definitely no horror",
        "drama, please no horror",
        "drama instead of horror",
        "drama rather than horror",
        "drama, not a fan of horror",
        "drama, don't want horror",
        "drama, I don't like horror",
        "drama, steer clear of horror",
        "drama, pass on horror",
        "drama, nothing scary",
        "drama, not scary",
        "drama, not too scary",
        "drama sans horror",
        "drama, zero horror",
        "drama, no horror stuff",
        "drama, no horror movies",
        "drama, non-horror",
        "drama, no horor",
    ] {
        let r = p(q);
        same(&mut bad, q, r.genres_not, vec![Horror]);
        same(&mut bad, q, r.genres, vec![Drama]);
    }
    for (q, not) in [
        ("comedy, nothing romantic", Romance),
        ("comedy, no romance", Romance),
        ("comedy, no musicals or music stuff", Music),
        ("comedy, not animated", Animation),
        ("comedy, no cartoons", Animation),
        ("comedy, not a kids movie", Family),
        ("comedy, no documentaries", Documentary),
        ("comedy, no sci-fi", SciFi),
        ("comedy, no fantasy stuff", Fantasy),
        ("comedy, no westerns", Western),
        ("comedy, no war films", War),
        ("comedy, no thrillers", Thriller),
        ("comedy, no action", Action),
        ("comedy, no dramas", Drama),
        ("comedy, nothing suspenseful", Thriller),
    ] {
        let r = p(q);
        same(&mut bad, q, r.genres_not.contains(&not), true);
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn kind_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for q in [
        "a comedy movie",
        "comedy film",
        "comedy flick",
        "comedy feature",
        "comedy moive",
        "comedy moovie",
        "comedy flim",
        "comedy films",
        "comedy movies",
        "comedy motion picture",
        "a funny picture",
    ] {
        same(&mut bad, q, p(q).kind, Some(Kind::Movie));
    }
    for q in [
        "a comedy series",
        "comedy show",
        "comedy tv show",
        "comedy tv series",
        "comedy on tv",
        "comedy television show",
        "comedy miniseries",
        "comedy mini-series",
        "comedy limited series",
        "comedy to binge",
        "a bingeable comedy",
        "comedy shows",
        "comedy tv-show",
        "comedy t.v. show",
        "comedy seris",
        "comedy programme",
        "sitcom",
        "comedy with multiple seasons",
    ] {
        same(&mut bad, q, p(q).kind, Some(Kind::Tv));
    }
    report(bad);
}

#[test]
fn language_paraphrases() {
    let mut bad: Vec<String> = Vec::new();
    for (q, lang) in [
        ("french comedy", "fr"),
        ("comedy in french", "fr"),
        ("french-language comedy", "fr"),
        ("comedy en francais", "fr"),
        ("a comedy from france", "fr"),
        ("spanish-language comedy", "es"),
        ("comedy in spanish", "es"),
        ("comedy en español", "es"),
        ("german comedy", "de"),
        ("germna comedy", "de"),
        ("comedy auf deutsch", "de"),
        ("italian comedy", "it"),
        ("japanese comedy", "ja"),
        ("korean comedy", "ko"),
        ("south korean comedy", "ko"),
        ("hindi comedy", "hi"),
        ("bollywood comedy", "hi"),
        ("chinese comedy", "zh"),
        ("mandarin comedy", "zh"),
        ("cantonese comedy", "cn"),
        ("russian comedy", "ru"),
        ("swedish comedy", "sv"),
        ("danish comedy", "da"),
        ("portuguese comedy", "pt"),
        ("english-language comedy", "en"),
    ] {
        let r = p(q);
        same(&mut bad, q, r.langs, vec![lang]);
        same(&mut bad, q, r.genres, vec![Comedy]);
    }
    report(bad);
}

#[test]
fn limits_are_not_lost_to_a_title_reading() {
    // Each of these is, or could be, somebody's title; the limit decides.
    let r = p("home alone we own");
    assert_eq!(r.owned, Some(true));
    let r = p("up under 90 minutes");
    assert_eq!(r.runtime_max, Some(89));
    let r = p("a submarine flick");
    assert_eq!(r.kind, Some(Kind::Movie));
    let r = p("jaws movie");
    assert_eq!(r.kind, Some(Kind::Movie));
    assert_eq!(r.title.map(|t| t.title).as_deref(), Some("Jaws"));
    let r = p("alien, no horror");
    assert_eq!(r.genres_not, vec![Horror]);
    let r = p("heat we haven't seen");
    assert_eq!(r.watched, Some(false));
    let r = p("shows like the matrix");
    assert_eq!(r.kind, Some(Kind::Tv));
    assert_eq!(like(&r), ["The Matrix"]);
    let r = p("movies like alien from the 90s");
    assert_eq!(r.kind, Some(Kind::Movie));
    assert_eq!((r.year_min, r.year_max), (Some(1990), Some(1999)));
}

// ---- limits by generation ------------------------------------------------------
//
// Hand-written phrasings only cover what someone thought of. This composes
// requests instead: a few limits of different kinds, each in one of its
// wordings, in random order, with random lead-ins, separators and sign-offs,
// and (in the second test) a typo in one word. Every limit put in must come
// out. It is how the "a negation three words back flips ownership" class of
// bug is found: no single phrasing is wrong, the combination is.

/// Small deterministic generator (the tests must not depend on a seed from
/// the clock): a 64-bit LCG, top bits out.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % n
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next(items.len())]
    }
}

type Check = Box<dyn Fn(&Parsed) -> bool>;

/// One limit in one wording: the text, the genres it mentions (so two
/// pieces never contradict each other) and the test that it was read.
struct Piece {
    text: String,
    genres: Vec<Genre>,
    check: Check,
}

fn piece(text: &str, genres: &[Genre], check: impl Fn(&Parsed) -> bool + 'static) -> Piece {
    Piece {
        text: text.to_string(),
        genres: genres.to_vec(),
        check: Box::new(check),
    }
}

#[rustfmt::skip]
fn limit_piece(kind: usize, rng: &mut Lcg) -> Piece {
    match kind {
        0 => {
            let t = *rng.pick(&[
                "in our library", "from what we own", "that we own", "we already have", "we own",
                "from our collection", "on the shelf", "in the library", "that we've got",
                "out of what we own", "already in our library", "from the library",
                "that we already own", "in my library",
            ]);
            piece(t, &[], |p| p.owned == Some(true))
        }
        1 => {
            let t = *rng.pick(&[
                "we don't own", "that we don't have yet", "to add to the library (not one we have)",
                "not in our library", "to add", "we don't have", "that isn't in our library",
                "worth adding", "not one we own", "to add to the library", "that we do not own",
                "not in the library yet", "we don't already have",
            ]);
            piece(t, &[], |p| p.owned == Some(false))
        }
        2 => {
            let (t, who): (&str, &[&str]) = *rng.pick(&[
                ("we haven't seen", &[][..]), ("that sam hasn't seen", &["sam"]),
                ("neither kid nor sam has seen", &["kid", "sam"]),
                ("sam and alex both haven't seen", &["sam", "alex"]),
                ("new to me (not watched)", &[]), ("we havent seen yet", &[]),
                ("alex hasn't watched yet", &["alex"]), ("unwatched", &[]),
                ("that kid hasn't seen", &["kid"]), ("nobody has seen", &[]),
                ("that we have not watched", &[]), ("i haven't seen", &[]),
            ]);
            let who: Vec<String> = who.iter().map(|w| w.to_string()).collect();
            piece(t, &[], move |p| p.watched == Some(false) && p.watchers == who)
        }
        3 => {
            let (t, lo, hi): (&str, Option<u32>, Option<u32>) = *rng.pick(&[
                ("under two hrs", None, Some(119)), ("< 90 min", None, Some(89)),
                ("90 mins or less", None, Some(90)), ("max 95 minutes", None, Some(95)),
                ("no longer than 1h45", None, Some(105)),
                ("shorter than an hour and 40 minutes", None, Some(99)),
                ("less than 110 minutes", None, Some(109)), ("under 80 minutes", None, Some(79)),
                ("not too long", None, Some(NOT_LONG_MAX)), ("2.5 hrs or more", Some(150), None),
                ("over 2 hours", Some(121), None), ("at least 100 minutes", Some(100), None),
                ("under an hour and a half", None, Some(89)), ("2 hours max", None, Some(120)),
                ("under 100 minutes", None, Some(99)), ("at most 2 hours", None, Some(120)),
            ]);
            piece(t, &[], move |p| (p.runtime_min, p.runtime_max) == (lo, hi))
        }
        4 => {
            let (t, lo, hi): (&str, Option<i32>, Option<i32>) = *rng.pick(&[
                ("'80s", Some(1980), Some(1989)), ("00s", Some(2000), Some(2009)),
                ("2010s era", Some(2010), Some(2019)), ("from the 2020s", Some(2020), Some(2029)),
                ("pre-1990", None, Some(1989)), ("before 1960", None, Some(1959)),
                ("made before 1985", None, Some(1984)), ("since 2015", Some(2015), None),
                ("after 2018", Some(2019), None), ("from 1980 to 1985", Some(1980), Some(1985)),
                ("made between 2015 and 2025", Some(2015), Some(2025)),
                ("from 2011", Some(2011), Some(2011)), ("1960s", Some(1960), Some(1969)),
                ("in the nineties", Some(1990), Some(1999)), ("2005 or later", Some(2005), None),
                ("older than 1975", None, Some(1974)), ("from the 70s", Some(1970), Some(1979)),
            ]);
            piece(t, &[], move |p| (p.year_min, p.year_max) == (lo, hi))
        }
        5 => {
            let (t, k) = *rng.pick(&[
                ("movie", Kind::Movie), ("film", Kind::Movie), ("flick", Kind::Movie),
                ("films", Kind::Movie), ("movies", Kind::Movie), ("tv series", Kind::Tv),
                ("series", Kind::Tv), ("tv show", Kind::Tv), ("show", Kind::Tv),
            ]);
            piece(t, &[], move |p| p.kind == Some(k))
        }
        6 => {
            let (t, g) = *rng.pick(&[
                ("war", War), ("western", Western), ("fantasy", Fantasy), ("docu", Documentary),
                ("sifi", SciFi), ("cartoon", Animation), ("comedy", Comedy), ("funny", Comedy),
                ("history", History), ("horror", Horror), ("sci-fi", SciFi),
                ("animated", Animation), ("thriller", Thriller), ("drama", Drama),
                ("romance", Romance), ("crime", Crime),
            ]);
            piece(t, &[g], move |p| p.genres.contains(&g) && !p.genres_not.contains(&g))
        }
        7 => {
            let (t, gs): (&str, &[Genre]) = *rng.pick(&[
                ("no musicals or music stuff", &[Music][..]), ("but not horror", &[Horror]),
                ("no westerns", &[Western]), ("no fantasy stuff", &[Fantasy]),
                ("but not animated", &[Animation]), ("nothing scary", &[Horror]),
                ("no horror or sci-fi", &[Horror, SciFi]), ("without romance", &[Romance]),
                ("not a documentary", &[Documentary]), ("no war films", &[War]),
                ("no cartoons", &[Animation]), ("anything but a western", &[Western]),
            ]);
            let gs2 = gs.to_vec();
            piece(t, gs, move |p| {
                gs2.iter().all(|g| p.genres_not.contains(g) && !p.genres.contains(g))
            })
        }
        8 => {
            let (t, max) = *rng.pick(&[
                ("pg or g", 1u8), ("nothing above pg-13", 2), ("rated PG or lower", 1),
                ("nothing rated higher than PG", 1), ("PG-13 or under", 2),
                ("rated PG-13 or below", 2), ("up to PG", 1),
            ]);
            piece(t, &[], move |p| p.cert_max == Some(max))
        }
        _ => {
            let (t, l) = *rng.pick(&[
                ("spanish-language", "es"), ("in french", "fr"), ("german", "de"),
                ("korean", "ko"), ("in japanese", "ja"), ("italian", "it"),
            ]);
            piece(t, &[], move |p| p.langs == [l])
        }
    }
}

/// A request of two to four limits of different kinds, and their checks.
fn compose(rng: &mut Lcg) -> (String, Vec<(String, Check)>) {
    const LEAD: &[&str] = &[
        "",
        "",
        "looking for",
        "can you find",
        "we want",
        "gimme",
        "tonight we want",
        "ok so we need",
        "something for me:",
        "help us pick",
        "bored, need",
        "recommend",
        "i want to watch",
        "got any",
        "please find",
        "in the mood for",
        "show me",
    ];
    const NOUN: &[&str] = &["something", "anything", "stuff", "a good one", "one", "sth"];
    const JOIN: &[&str] = &[" ", " ", ", ", " and ", " - ", ", "];
    const TAIL: &[&str] = &["", "", "", " pls", " please", " lol", " tonight", " thanks"];
    // Owned and not-owned are one kind of limit; a request has at most one.
    let mut kinds: Vec<usize> = (1..10).collect();
    let mut chosen: Vec<Piece> = Vec::new();
    let want = 2 + rng.next(3);
    while chosen.len() < want && !kinds.is_empty() {
        let mut k = kinds.remove(rng.next(kinds.len()));
        if k == 1 && rng.next(2) == 0 {
            k = 0;
        }
        let p = limit_piece(k, rng);
        // No genre both asked for and excluded.
        if chosen
            .iter()
            .any(|c| c.genres.iter().any(|g| p.genres.contains(g)))
        {
            continue;
        }
        chosen.push(p);
    }
    let mut text = String::from(*rng.pick(LEAD));
    if rng.next(3) > 0 {
        text.push(' ');
        text.push_str(rng.pick(NOUN));
    }
    let mut checks = Vec::new();
    let mut after_exclusion = false;
    for (i, p) in chosen.into_iter().enumerate() {
        // "no westerns and crime" excludes both in plain English; a genre
        // wanted after an exclusion needs its comma.
        let join = if i == 0 {
            " "
        } else if after_exclusion {
            ", "
        } else {
            rng.pick(JOIN)
        };
        after_exclusion = p.text.starts_with("no ")
            || p.text.starts_with("but not")
            || p.text.starts_with("nothing")
            || p.text.starts_with("without")
            || p.text.starts_with("not a")
            || p.text.starts_with("anything but");
        text.push_str(join);
        text.push_str(&p.text);
        checks.push((p.text, p.check));
    }
    text.push_str(rng.pick(TAIL));
    (text.trim().to_string(), checks)
}

/// The kind of slip people make: a doubled letter or two swapped ones, in
/// one word of five letters or more (not a household name: those are data).
fn typo(text: &str, rng: &mut Lcg) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let eligible: Vec<usize> = (0..words.len())
        .filter(|&i| {
            let w = words[i];
            w.len() >= 5
                && w.chars().all(|c| c.is_ascii_lowercase())
                && !["sam", "alex", "kid"].contains(&w)
        })
        .collect();
    if eligible.is_empty() {
        return text.to_string();
    }
    let at = *rng.pick(&eligible);
    let mut chars: Vec<char> = words[at].chars().collect();
    let i = 1 + rng.next(chars.len() - 2);
    if rng.next(2) == 0 {
        chars.insert(i, chars[i]);
    } else {
        chars.swap(i, i + 1);
    }
    let mut out: Vec<String> = words.iter().map(|w| w.to_string()).collect();
    out[at] = chars.into_iter().collect();
    out.join(" ")
}

fn missed(request: &str, checks: &[(String, Check)]) -> Vec<String> {
    let parsed = p(request);
    checks
        .iter()
        .filter(|(_, check)| !check(&parsed))
        .map(|(text, _)| format!("{request:?} lost {text:?}: {}", parsed.to_json()))
        .collect()
}

#[test]
fn every_limit_in_a_composed_request_is_read() {
    let mut rng = Lcg(20_261_223);
    let mut bad: Vec<String> = Vec::new();
    let rounds = 1500;
    for _ in 0..rounds {
        let (request, checks) = compose(&mut rng);
        bad.extend(missed(&request, &checks));
    }
    assert!(
        bad.is_empty(),
        "{} limits lost in {rounds} composed requests; the first:\n{}",
        bad.len(),
        bad.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn every_limit_survives_a_typo() {
    let mut rng = Lcg(7_919);
    let mut bad: Vec<String> = Vec::new();
    let rounds = 1500;
    for _ in 0..rounds {
        let (request, checks) = compose(&mut rng);
        bad.extend(missed(&typo(&request, &mut rng), &checks));
    }
    assert!(
        bad.is_empty(),
        "{} limits lost in {rounds} typo'd requests; the first:\n{}",
        bad.len(),
        bad.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn limit_words_nobody_read_are_reported() {
    // Understood requests report nothing.
    for q in [
        "comedy under 90 minutes we own",
        "90s action no horror",
        "the matrix",
    ] {
        assert!(p(q).unread.is_empty(), "{q}: {:?}", p(q).unread);
    }
    // A limit in a shape the grammar does not know is named, not dropped
    // in silence.
    let r = p("comedy with the minutes kept low");
    assert_eq!(r.unread, vec!["minutes"]);
    assert_eq!(r.to_json()["not_understood"], json!(["minutes"]));
    let r = p("comedy rated by critics");
    assert_eq!(r.unread, vec!["rated"]);
    // "isn't very long" is never read as "long".
    let r = p("a comedy that isn't very long");
    assert_eq!((r.runtime_min, r.runtime_max), (None, Some(NOT_LONG_MAX)));
}

/// One edit to a well-known title still names it: every kind of slip, at
/// sampled positions, for every famous title of the pocket catalog.
#[test]
fn a_well_known_title_survives_one_edit() {
    let mut rng = Lcg(424_242);
    let mut bad: Vec<String> = Vec::new();
    for (i, &(title, _, _, votes)) in TITLES.iter().enumerate() {
        let folded = text::words(title).join(" ");
        if votes < 2000 || text::squash(title).len() < 6 {
            continue;
        }
        let chars: Vec<char> = folded.chars().collect();
        for _ in 0..40 {
            let at = 1 + rng.next(chars.len() - 2);
            if !chars[at].is_ascii_lowercase() || !chars[at + 1].is_ascii_lowercase() {
                continue;
            }
            let mut c = chars.clone();
            match rng.next(5) {
                0 => c.swap(at, at + 1),
                1 => c.insert(at, c[at]),
                2 => {
                    c.remove(at);
                }
                3 => c[at] = (b'a' + rng.next(26) as u8) as char,
                _ => c.insert(at, (b'a' + rng.next(26) as u8) as char),
            }
            let typed: String = c.into_iter().collect();
            // A slip that lands on another real title is that title.
            if Fake.title(&text::squash(&typed)).is_some() {
                continue;
            }
            // One edit from two titles at once ("alies": Alien, Aliens) is
            // anybody's guess; either is an answer.
            let key = text::squash(&typed);
            let near: Vec<u32> = (0..TITLES.len() as u32)
                .filter(|&j| {
                    text::edit_distance(&text::squash(TITLES[j as usize].0), &key, 1).is_some()
                })
                .collect();
            let got = p(&typed).title.map(|t| t.doc);
            if got != Some(i as u32) && !(near.len() > 1 && got.is_some_and(|g| near.contains(&g)))
            {
                bad.push(format!("{typed:?} (for {title:?}) named {got:?}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} slips lost their title:\n{}",
        bad.len(),
        bad.join("\n")
    );
    // And a real title one letter from a famous one stays itself.
    assert_eq!(
        p("aliens").title.map(|t| t.title).as_deref(),
        Some("Aliens")
    );
    assert_eq!(p("alien").title.map(|t| t.title).as_deref(), Some("Alien"));
}

/// Check the parser against a file of requests with their true limits (the
/// grader's JSON lines: `query`, `member`, `members`, `hard`). Ignored by
/// default; run with
/// `LIMITS_FILE=path cargo test -p recommender --lib limits_file -- --ignored --nocapture`.
/// A limit counts as read when what was parsed is at least as strict.
#[test]
#[ignore = "needs LIMITS_FILE"]
fn limits_file_sweep() {
    let Ok(path) = std::env::var("LIMITS_FILE") else {
        return;
    };
    let level = |c: &str| super::super::lexicon::severity(c);
    let (mut requests, mut failed) = (0, 0);
    let mut by_limit: std::collections::BTreeMap<String, usize> = Default::default();
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let r: Value = serde_json::from_str(line).unwrap();
        let q = r["query"].as_str().unwrap();
        let parsed = p(q);
        let mut askers: Vec<String> = r["member"].as_str().map(String::from).into_iter().collect();
        askers.extend(
            r["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(String::from)),
        );
        let ids = |v: &Value| -> Vec<u64> {
            v.as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_u64)
                .collect()
        };
        let has = |gs: &[Genre], id: u64| gs.iter().any(|g| g.ids().contains(&(id as u16)));
        let mut missed: Vec<&str> = Vec::new();
        for (key, want) in r["hard"].as_object().unwrap() {
            let ok = match key.as_str() {
                "max_runtime" => parsed
                    .runtime_max
                    .is_some_and(|m| u64::from(m) <= want.as_u64().unwrap()),
                "min_runtime" => parsed
                    .runtime_min
                    .is_some_and(|m| u64::from(m) >= want.as_u64().unwrap()),
                "year_max" => parsed
                    .year_max
                    .is_some_and(|y| i64::from(y) <= want.as_i64().unwrap()),
                "year_min" => parsed
                    .year_min
                    .is_some_and(|y| i64::from(y) >= want.as_i64().unwrap()),
                "genres_any" => {
                    let any = ids(want);
                    let within = |g: &Genre| g.ids().iter().all(|i| any.contains(&u64::from(*i)));
                    parsed.genres.iter().any(within)
                        || parsed
                            .genres_any
                            .iter()
                            .any(|group| group.iter().all(within))
                }
                "genres_all" => ids(want).iter().all(|&i| has(&parsed.genres, i)),
                "genres_none" => ids(want).iter().all(|&i| has(&parsed.genres_not, i)),
                "max_certification" => parsed
                    .cert_max
                    .is_some_and(|m| Some(m) <= level(want.as_str().unwrap())),
                "owned" => parsed.owned == want.as_bool(),
                "unwatched_by" => {
                    let who: Vec<String> = want
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|m| m.as_str().unwrap().to_string())
                        .collect();
                    let checked = if parsed.watchers.is_empty() {
                        &askers
                    } else {
                        &parsed.watchers
                    };
                    parsed.watched == Some(false) && who.iter().all(|m| checked.contains(m))
                }
                "language" => parsed.langs == [want.as_str().unwrap()],
                "kind" => parsed.kind.map(Kind::as_str) == want.as_str(),
                _ => true,
            };
            if !ok {
                missed.push(key);
                *by_limit.entry(key.clone()).or_default() += 1;
            }
        }
        requests += 1;
        if !missed.is_empty() {
            failed += 1;
            println!(
                "MISS {missed:?} | {q} | want {} | got {}",
                r["hard"],
                parsed.to_json()
            );
        }
    }
    println!("limits file: {failed} of {requests} requests lose a limit; by limit {by_limit:?}");
}
