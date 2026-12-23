"""Tiered word list for the subtitle language detector.

This file necessarily spells out offensive words, including slurs: a filter
cannot mute what it cannot name. Levels follow the shared contract:
1 mild, 2 moderate, 3 strong (strong includes slurs and explicit sexual terms).

Entry: (level, "term", flags). A term with spaces is a phrase, matched on
consecutive words. Flags:
  n  noun: also match the plural
  v  verb: also match -s, -ed, -ing, -in', -er, -ers (with consonant doubling)
  y  also match the -y / -ier / -iest adjective
  a  ambiguous in ordinary speech: reported with low confidence
  N  doubles as a name: skipped when it is capitalised like one (see language.py)
"""

ENTRIES = [
    # ---- level 1: mild
    (1, "damn", "v"), (1, "damnit", ""), (1, "dammit", ""), (1, "darn", "a"),
    (1, "hell", "n"), (1, "crap", "vy"), (1, "bloody", "a"), (1, "arse", "n"), (1, "ass", "n"),
    (1, "piss", "v"), (1, "pissy", ""), (1, "bugger", "v"), (1, "sodding", ""), (1, "sod off", ""),
    (1, "sod it", ""), (1, "turd", "n"), (1, "boob", "n"), (1, "booby", "a"), (1, "boobies", ""),
    (1, "hooker", "n"), (1, "pimp", "n"), (1, "badass", "n"), (1, "smartass", "n"), (1, "kickass", ""),
    (1, "hardass", "n"), (1, "screw you", ""), (1, "screw him", ""), (1, "screw her", ""),
    (1, "screw them", ""), (1, "screw that", ""), (1, "screw this", ""), (1, "screwed up", ""),
    (1, "oh my god", ""), (1, "jesus christ", ""), (1, "for christ's sake", ""), (1, "for christ sake", ""),
    (1, "for god's sake", ""), (1, "for god sake", ""), (1, "swear to god", ""), (1, "good god", ""),
    (1, "my god", ""), (1, "oh god", ""), (1, "god almighty", ""), (1, "christ almighty", ""),
    (1, "bollocking", ""), (1, "assed", ""), (1, "halfassed", ""), (1, "butthead", "n"), (1, "butthole", "n"),
    # ---- level 2: moderate
    (2, "shit", "vy"), (2, "shite", "n"), (2, "bullshit", "v"), (2, "horseshit", ""), (2, "dipshit", "n"),
    (2, "shithead", "n"), (2, "shithole", "n"), (2, "shitshow", ""), (2, "shitfaced", ""),
    (2, "shitload", "n"), (2, "apeshit", ""), (2, "batshit", ""), (2, "chickenshit", ""),
    (2, "bitch", "vy"), (2, "son of a bitch", ""), (2, "sons of bitches", ""), (2, "sonofabitch", ""),
    (2, "bastard", "n"), (2, "asshole", "n"), (2, "arsehole", "n"), (2, "asshat", "n"), (2, "asswipe", "n"),
    (2, "dumbass", "n"), (2, "jackass", "n"), (2, "fatass", "n"), (2, "lardass", "n"),
    (2, "dick", "nN"), (2, "dickhead", "n"), (2, "dickwad", "n"), (2, "dickish", ""),
    (2, "prick", "n"), (2, "wanker", "n"), (2, "wank", "v"), (2, "tosser", "n"), (2, "bollocks", ""),
    (2, "bellend", "n"), (2, "knobhead", "n"), (2, "tit", "n"), (2, "titty", ""), (2, "titties", ""),
    (2, "slut", "ny"), (2, "whore", "v"), (2, "skank", "ny"), (2, "slag", "n"),
    (2, "goddamn", ""), (2, "goddamned", ""), (2, "goddammit", ""), (2, "goddamnit", ""),
    (2, "god damn", ""), (2, "god damned", ""), (2, "god dammit", ""),
    (2, "douche", "n"), (2, "douchebag", "n"), (2, "piss off", ""), (2, "pissed off", ""),
    (2, "shag", "v"), (2, "horny", ""), (2, "retard", "n"), (2, "retarded", ""), (2, "spaz", "n"),
    (2, "spastic", "a"), (2, "porn", ""), (2, "porno", "n"), (2, "orgy", ""), (2, "orgies", ""),
    (2, "orgasm", "v"), (2, "threesome", "n"), (2, "masturbate", "v"), (2, "masturbation", ""),
    (2, "ejaculate", "v"), (2, "ejaculation", ""), (2, "sodomy", ""), (2, "sodomize", "v"),
    (2, "anal", "a"), (2, "nympho", "n"), (2, "boner", "n"), (2, "erection", "n"), (2, "hard-on", "n"),
    (2, "spunk", "a"), (2, "fanny", "aN"), (2, "queer", "na"), (2, "negro", "na"), (2, "negroes", "a"),
    (2, "kraut", "n"), (2, "honky", ""), (2, "chinaman", ""), (2, "half-breed", "n"), (2, "coolie", "n"),
    (2, "up yours", ""), (2, "kiss my ass", ""), (2, "kiss my arse", ""),
    (2, "balls deep", ""), (2, "ballsack", "n"), (2, "nutsack", "n"), (2, "scrotum", "n"),
    (1, "penis", "n"), (1, "vagina", "n"), (2, "lesbo", "n"),
    # ---- level 3: strong language
    (3, "fuck", "v"), (3, "fucker", "n"), (3, "motherfucker", "n"), (3, "motherfucking", ""),
    (3, "fuk", "a"), (3, "fck", ""), (2, "effing", "a"), (2, "feck", "va"),
    (3, "cunt", "ny"), (3, "cock", "nN"), (3, "cocksucker", "n"), (3, "cocksucking", ""),
    (3, "cockhead", "n"), (3, "pussy", "N"), (3, "pussies", ""), (3, "twat", "n"), (3, "minge", ""),
    # ---- level 3: explicit sexual terms
    (3, "blowjob", "n"), (3, "blow job", ""), (3, "blow jobs", ""), (3, "handjob", "n"),
    (3, "hand job", ""), (3, "hand jobs", ""), (3, "rimjob", "n"), (3, "rim job", ""),
    (3, "cum", "va"), (3, "cumshot", "n"), (3, "jizz", "v"), (3, "dildo", "n"), (3, "clit", "n"),
    (3, "clitoris", ""), (3, "jerk off", ""), (3, "jerking off", ""), (3, "jerked off", ""),
    (3, "jack off", ""), (3, "jacking off", ""), (3, "jacked off", ""), (3, "fellatio", ""),
    (3, "cunnilingus", ""), (3, "gangbang", "v"), (3, "gang bang", ""), (3, "deepthroat", "v"),
    (3, "deep throat", "a"), (3, "milf", "n"), (3, "bukkake", ""), (3, "suck my dick", ""),
    (3, "suck my cock", ""), (3, "suck his dick", ""), (3, "suck his cock", ""), (3, "sucking dick", ""),
    (3, "sucking cock", ""), (3, "eat me out", ""), (3, "go down on", "a"), (3, "anal sex", ""),
    (3, "oral sex", ""), (3, "tit job", ""), (3, "titfuck", "v"), (3, "fingerbang", "v"),
    # ---- level 3: slurs
    (3, "nigger", "n"), (3, "nigga", "n"), (3, "niggaz", ""), (3, "faggot", "ny"), (3, "fag", "na"),
    (3, "dyke", "nN"), (3, "tranny", ""), (3, "trannies", ""), (3, "shemale", "n"), (3, "kike", "n"),
    (3, "chink", "na"), (3, "gook", "n"), (3, "spic", "n"), (3, "wetback", "n"), (3, "beaner", "n"),
    (3, "coon", "nN"), (3, "paki", "n"), (3, "towelhead", "n"), (3, "raghead", "n"), (3, "jap", "nN"),
    (3, "wop", "n"), (3, "dago", "n"), (3, "darkie", "n"), (3, "darky", ""), (3, "wog", "n"),
    (3, "golliwog", "n"), (3, "homo", "na"), (3, "poofter", "n"), (3, "pikey", "n"), (3, "yid", "n"),
    (3, "squaw", "n"), (3, "injun", "n"), (3, "sambo", "N"), (3, "jigaboo", "n"), (3, "porch monkey", ""),
    (3, "sand nigger", ""), (3, "camel jockey", ""), (3, "zipperhead", "n"), (3, "carpet muncher", ""),
    (3, "mongoloid", "n"),
]

# A token containing one of these anywhere is at least this level, whatever is
# glued around it ("clusterfuck", "fuckface", "absofuckinglutely").
SUBSTRINGS = [(3, "fuck"), (3, "motherf"), (2, "bitch"), (2, "bullshit"), (3, "nigg")]
# Prefix / suffix compounds ("shitbag", "horseshit", "cuntface").
AFFIXES = [(2, "shit"), (3, "cunt"), (3, "cocksuck"), (2, "dickhead"), (2, "asshole"), (2, "arsehole"),
           (3, "faggot")]
# Whole tokens that contain a listed string innocently.
INNOCENT = {
    "shitake", "shiitake", "mishit", "mishits", "niggard", "niggardly", "niggardliness", "niggle",
    "niggles", "niggling", "niggled", "snigger", "sniggers", "sniggered", "sniggering",
    "scunthorpe", "cockburn",
}

# Word sequences in which a listed word is innocent. The listed word is not
# reported when it is part of one of these.
SAFE_PHRASES = [
    "dick van dyke", "van dyke", "moby dick", "spic and span", "chink in", "chinks in",
    "cock a doodle", "cock and bull", "cock robin", "cock crowed", "cock crows", "cock crow", "cock of the walk", "blue tit", "great tit",
    "coal tit", "tit for tat", "pussy cat", "pussy willow", "pussy galore", "maine coon",
    "hell's kitchen", "hells kitchen", "hell's angels", "hells angels", "homo sapiens", "homo erectus",
    "cum laude", "summa cum", "magna cum", "bloody mary", "bloody sunday", "anal retentive",
    "fag end", "fag ends", "hell or high water",
]
# "bloody" before one of these is taken literally.
LITERAL_BLOODY = {
    "nose", "noses", "hand", "hands", "knife", "shirt", "face", "mess", "murder", "battle", "footprint",
    "footprints", "clothes", "wound", "wounds", "lip", "knuckles", "sword", "water", "sheets", "sheet",
    "rag", "rags", "towel", "handprint", "handprints", "fingerprint", "fingerprints", "massacre",
    "war", "glove", "gloves", "stump", "bandage", "bandages", "dress", "floor", "trail", "axe", "body",
}
# When a masked word ("s***") fits several entries, prefer these, in order.
COMMON_FIRST = ["fuck", "shit", "bitch", "damn", "hell", "ass", "dick", "cunt", "cock", "piss", "crap",
                "fucking", "fucked", "fucker", "shitty", "asshole", "bastard", "pussy", "bullshit",
                "motherfucker", "goddamn", "nigger", "nigga", "faggot", "whore", "slut", "twat", "prick"]

# ---- version 2 only (speech.find_hits); version 1 keeps the list above as it was.
# Contractions that become a listed word once the apostrophe is dropped.
CONTRACTIONS = {"he'll", "who're"}
# Mild words version 1 lacks: substitutes and exclamations.
EXTRA = {"heck": 1, "jeez": 1, "geez": 1, "sheesh": 1, "freaking": 1, "freakin": 1, "frigging": 1, "friggin": 1,
         "fricking": 1, "frickin": 1, "flipping": 1, "goddam": 2, "damnation": 1, "crikey": 1, "blimey": 1,
         "butt": 1, "butts": 1}
# "God" alone at the start of a sentence and followed by punctuation, as version 1 does for "Jesus".
EXCLAMATIONS = {"god": 1, "lord": 1}
# Content guides commonly put these with the moderate words, not the mild ones.
MODERATE = {"ass", "arse", "piss", "badass", "smartass", "hardass", "kickass", "assed", "halfassed", "butthole"}
