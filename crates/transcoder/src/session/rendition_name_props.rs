use super::*;
use proptest::prelude::*;
use std::collections::HashSet;

proptest! {
    /// Fix 1c00194: an English main track and an English commentary both
    /// went out as NAME="eng" in one group (RFC 8216 4.3.4.1.1 violation)
    /// and AVPlayer hid the commentary. Every NAME in a group differs after
    /// the pass; a rendition keeps its name unless an earlier one already
    /// holds it, and a renamed one still starts with its own name.
    #[test]
    fn every_rendition_in_a_group_gets_a_distinct_name(
        names in prop::collection::vec(
            prop::sample::select(vec![
                "eng", "spa", "Commentary", "Audio 2", "eng (2)", "eng (3)", "eng (2) (2)",
            ]),
            0..9,
        ),
    ) {
        let mut group: Vec<AudioRendition> = names
            .iter()
            .enumerate()
            .map(|(i, n)| AudioRendition {
                name: n.to_string(),
                language: None,
                is_default: i == 0,
                uri: (i > 0).then(|| format!("audio_{i}.m3u8")),
            })
            .collect();
        dedupe_rendition_names(&mut group);
        let mut earlier: HashSet<String> = HashSet::new();
        for (r, original) in group.iter().zip(&names) {
            if earlier.contains(*original) {
                prop_assert!(r.name != *original && r.name.starts_with(original), "{:?}", group);
            } else {
                prop_assert_eq!(r.name.as_str(), *original, "{:?}", group);
            }
            prop_assert!(earlier.insert(r.name.clone()), "NAME {:?} repeats: {:?}", r.name, group);
        }
    }
}
